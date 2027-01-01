// Allow in this module because of existing usage
#![allow(clippy::uninlined_format_args)]
use std::{
    collections::{HashMap, HashSet},
    ops::Not,
    path::Path,
    process::ExitCode,
    sync::{Once, atomic::Ordering},
    time::{Duration, Instant},
};

use crate::{
    drawing::*,
    render::*,
    shell::WindowElement,
    state::{AnvilState, Backend, take_presentation_feedback, update_primary_scanout_output},
};
use crate::{
    shell::WindowRenderElement,
    state::{DndIcon, SurfaceDmabufFeedback},
};
#[cfg(feature = "renderer_sync")]
use smithay::backend::drm::compositor::PrimaryPlaneElement;
#[cfg(feature = "egl")]
use smithay::backend::renderer::ImportEgl;
#[cfg(feature = "debug")]
use smithay::backend::renderer::multigpu::MultiTexture;
use smithay::{
    backend::{
        SwapBuffersError,
        allocator::{
            Fourcc, Modifier,
            dmabuf::Dmabuf,
            format::FormatSet,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            CreateDrmNodeError, DrmDevice, DrmDeviceFd, DrmError, DrmEvent, DrmEventMetadata, DrmEventTime, DrmNode, DrmSurface, GbmBufferedSurface, NodeType,
            compositor::{DrmCompositor, FrameFlags},
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements},
        },
        egl::{self, EGLContext, EGLDevice, EGLDisplay, context::ContextPriority},
        input::InputEvent,
        libinput::LibinputInputBackend,
        renderer::{
            DebugFlags, ExportMem, ImportAll, ImportDma, ImportMem, ImportMemWl, Renderer,
            damage::Error as OutputDamageTrackerError,
            element::{AsRenderElements, Element, Kind, RenderElement, RenderElementStates, memory::MemoryRenderBuffer},
            gles::{Capability, GlesRenderer},
            multigpu::{GpuManager, MultiRenderer, gbm::GbmGlesBackend},
            sync::SyncPoint,
        },
        session::{
            Event as SessionEvent, Session,
            libseat::{self, LibSeatSession},
        },
        udev::{UdevBackend, UdevEvent, all_gpus, primary_gpu},
    },
    desktop::{
        space::{Space, SurfaceTree},
        utils::OutputPresentationFeedback,
    },
    input::{keyboard::LedState, pointer::CursorImageStatus},
    output::{Mode as WlMode, Output, OutputModeSource, PhysicalProperties},
    reexports::{
        calloop::{
            EventLoop, LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        drm::{
            Device as _,
            control::{AtomicCommitFlags, Device, Mode as DrmMode, ModeTypeFlags, connector, crtc},
        },
        input::{DeviceCapability, Libinput},
        rustix::fs::OFlags,
        wayland_protocols::wp::{linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1, presentation_time::server::wp_presentation_feedback},
        wayland_server::{Display, DisplayHandle, protocol::wl_surface},
    },
    utils::{DeviceFd, IsAlive, Logical, Monotonic, Point, Scale, Time},
    wayland::{
        dmabuf::{DmabufFeedback, DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        drm_lease::{DrmLease, DrmLeaseBuilder, DrmLeaseHandler, DrmLeaseRequest, DrmLeaseState, LeaseRejected},
        drm_syncobj::{DrmSyncobjHandler, DrmSyncobjState, supports_syncobj_eventfd},
        presentation::Refresh,
    },
};
use smithay_drm_extras::{
    display_info,
    drm_scanner::{DrmScanEvent, DrmScanner},
};
use tracing::{debug, error, info, trace, warn};

mod seen_monitors;
mod shared_probe;
#[cfg(test)]
mod sleep_tests;

// we cannot simply pick the first supported format of the intersection of *all* formats, because:
// - we do not want something like Abgr4444, which looses color information, if something better is available
// - some formats might perform terribly
// - we might need some work-arounds, if one supports modifiers, but the other does not
//
// So lets just pick `ARGB2101010` (10-bit) or `ARGB8888` (8-bit) for now, they are widely supported.
const SUPPORTED_FORMATS: &[Fourcc] = &[Fourcc::Abgr2101010, Fourcc::Argb2101010, Fourcc::Abgr8888, Fourcc::Argb8888];
const SUPPORTED_FORMATS_8BIT_ONLY: &[Fourcc] = &[Fourcc::Abgr8888, Fourcc::Argb8888];

type UdevRenderer<'a> = MultiRenderer<'a, 'a, GbmGlesBackend<GlesRenderer, DrmDeviceFd>, GbmGlesBackend<GlesRenderer, DrmDeviceFd>>;

type FallbackFrames<'a> = DrmOutputRenderElements<UdevRenderer<'a>, OutputRenderElements<UdevRenderer<'a>, WindowRenderElement<UdevRenderer<'a>>>>;

// If a mode needs more bandwidth, Smithay can retry on every output
// on this card. A commit on a cleared output would turn it back on.
fn fallback_frames<'a, 'o>(sleeping: bool, off: &std::collections::HashSet<String>, screens: impl IntoIterator<Item = (crtc::Handle, &'o Output)>) -> FallbackFrames<'a> {
    let mut frames = FallbackFrames::default();
    if sleeping || !off.is_empty() {
        for (crtc, output) in screens {
            if sleeping || off.contains(&output.name()) {
                frames.skip_output(crtc);
            }
        }
    }
    frames
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct UdevOutputId {
    device_id: DrmNode,
    crtc: crtc::Handle,
}

pub struct UdevData {
    pub session: LibSeatSession,
    dh: DisplayHandle,
    dmabuf_state: (DmabufState, Option<DmabufGlobal>),
    /// Clients' new buffers, checked off the loop (`dmabuf_check`).
    dmabuf_checks: Option<crate::dmabuf_check::Checks>,
    syncobj_state: Option<DrmSyncobjState>,
    primary_gpu: DrmNode,
    gpus: GpuManager<GbmGlesBackend<GlesRenderer, DrmDeviceFd>>,
    readbacks: Vec<(DrmNode, ShotBatch<DrmMapping>)>,
    backends: HashMap<DrmNode, BackendData>,
    pointer_element: PointerElement,
    #[cfg(feature = "debug")]
    fps_texture: Option<MultiTexture>,
    debug_flags: DebugFlags,
    keyboards: Vec<smithay::reexports::input::Device>,
    /// Touchpads and mice, configured from Preferences ▸ Touchpad & Mouse.
    pointers: Vec<smithay::reexports::input::Device>,
    /// The settings last applied, for devices plugged in later.
    input_settings: Option<olo_protocol::Settings>,
    /// Night-light gamma gains, for screens connected later.
    white_point: [f64; 3],
    /// The screens are off for idleness: nothing is rendered (a frame
    /// would turn them back on).
    displays_off: bool,
    /// Displays switched off one by one, by connector (the built-in
    /// panel at the bottom of its brightness: `set_output_on`).
    outputs_off: std::collections::HashSet<String>,
    loop_handle: smithay::reexports::calloop::LoopHandle<'static, AnvilState<UdevData>>,
    /// libinput and its event source (started again when Olo's touch
    /// filter changes: `touch_filter`).
    libinput: Option<(Libinput, RegistrationToken)>,
    /// The touch filter libinput loaded.
    touch_filter: Option<String>,
    /// The touchpad's reports' latencies (Activity's Touchpad card).
    touch: crate::touch_health::Track,
    /// Which palm model applies to the current set of pointing devices.
    palm_kind: Option<olo_palm::Kind>,
    /// Bumped by each change to the filter, so only the newest restart runs.
    filter_restart: u64,
    /// Where libinput's way to the devices says which pads it opened
    /// (`contacts`), and each pad's watch on the loop.
    pads_opened: smithay::reexports::calloop::channel::Sender<crate::contacts::Pad>,
    pad_watches: HashMap<std::path::PathBuf, RegistrationToken>,
    /// libinput on a thread of its own (`input_thread`, when wanted): the
    /// thread, the keyboards and pointing devices it last said it has, and
    /// the way its events and asks come to the loop (for its start).
    input_thread: Option<crate::input_thread::Handle>,
    /// The old thread is still closing devices before a replacement starts.
    input_thread_stopping: bool,
    thread_keyboards: Vec<crate::input_thread::Dev>,
    thread_pointers: Vec<crate::input_thread::Dev>,
    thread_senders: Option<(smithay::reexports::calloop::channel::Sender<Vec<crate::input_thread::Item>>, smithay::reexports::calloop::channel::Sender<crate::contacts::Request>)>,
    /// GPUs left asleep: nothing is plugged into them (`left_asleep`).
    /// Opened when a display is.
    dormant: HashMap<DrmNode, std::path::PathBuf>,
    /// Remote Desktop's display, while a device is connected
    /// (`remote_screen`).
    remote: Option<remote_screen::RemoteScreen>,
    /// The monitor last seen on each connector, for one that comes back
    /// without its EDID (`seen_monitors`).
    seen_monitors: seen_monitors::SeenMonitors,
}

#[path = "udev_remote.rs"]
mod remote_screen;

/// Whether the GPU whose card is `path` is left asleep: NVIDIA's (beside
/// the primary GPU), with no display plugged into it. Opening it (its
/// DRM device, its EGL display: NVIDIA's EGL driver) woke it from its
/// sleep (D3cold) and waited for it, ~2.3 s, at every app_server start,
/// a reload's too, and it slept again with nothing to do. Its
/// connectors' status, as sysfs keeps it, is read without asking the
/// GPU; one never probed ("unknown") counts as plugged in.
fn left_asleep(path: &Path) -> bool {
    let Some(card) = path.file_name().and_then(|n| n.to_str()) else { return false };
    let sys = Path::new("/sys/class/drm").join(card);
    let driver = std::fs::read_link(sys.join("device/driver")).ok().and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()));
    if driver.as_deref() != Some("nvidia") {
        return false;
    }
    let prefix = format!("{card}-");
    let statuses: Vec<String> = std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| std::fs::read_to_string(e.path().join("status")).unwrap_or_default().trim().to_owned())
        .collect();
    statuses.iter().all(|s| s == "disconnected")
}

/// The seat a test app_server takes (`OLO_TEST_SEAT`): its devices only
/// (a virtual display and mouse put on a seat of their own,
/// `tools/dev/cursor-thread-check`), never the person's. libseat's noop
/// session, which such a test runs in, calls every seat "seat0".
fn test_seat() -> Option<String> {
    std::env::var("OLO_TEST_SEAT").ok().filter(|s| !s.is_empty())
}

impl UdevData {
    /// The seat: the session's, or a test's.
    fn seat(&self) -> String {
        test_seat().unwrap_or_else(|| self.session.seat())
    }

    pub fn set_debug_flags(&mut self, flags: DebugFlags) {
        if self.debug_flags != flags {
            self.debug_flags = flags;

            for backend in self.backends.values_mut() {
                for surface in backend.surfaces.values_mut() {
                    surface.drm_output.set_debug_flags(flags);
                }
            }
        }
    }

    pub fn debug_flags(&self) -> DebugFlags {
        self.debug_flags
    }
}

impl DmabufHandler for AnvilState<UdevData> {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.backend_data.dmabuf_state.0
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        // Checked off the loop (`dmabuf_check`); here only if that can't be.
        let (dmabuf, notifier) = match &mut self.backend_data.dmabuf_checks {
            Some(checks) => match checks.start(dmabuf, notifier) {
                None => return,
                Some(back) => back,
            },
            None => (dmabuf, notifier),
        };
        self.dmabuf_checked(dmabuf, notifier, true, None);
    }
}

impl AnvilState<UdevData> {
    /// Import a checked buffer, tell the client whether it is good, and let
    /// its commits waiting for that through.
    fn dmabuf_checked(&mut self, dmabuf: Dmabuf, notifier: ImportNotifier, ok: bool, gate: Option<crate::dmabuf_check::Gate>) {
        // The worker checks the primary GPU alone. Smithay's MultiRenderer
        // can import another GPU's layout on that GPU and copy from it.
        let gpus = &mut self.backend_data.gpus;
        let can_import = ok || gpus.devices().is_ok_and(|mut devices| devices.nth(1).is_some());
        let imported = can_import && gpus.single_renderer(&self.backend_data.primary_gpu).and_then(|mut renderer| renderer.import_dmabuf(&dmabuf, None)).is_ok();
        if let Some(checks) = &self.backend_data.dmabuf_checks {
            checks.bound();
        }
        if imported {
            if dmabuf.node().is_none() {
                dmabuf.set_node(self.backend_data.primary_gpu);
            }
            let _ = notifier.successful::<AnvilState<UdevData>>();
        } else {
            notifier.failed();
        }
        if let Some(gate) = gate {
            self.gate_opened(&gate);
        }
    }
}

impl UdevData {
    /// Start libinput (again: devices come back as new), with Olo's
    /// touch filter for the current settings and any plugins installed
    /// system-wide.
    fn start_libinput(&mut self) {
        // A context assigned before activation can lose every device to
        // denied opens; resume alone won't enumerate them again.
        if !self.session.is_active() || self.input_thread_stopping {
            return;
        }
        let threaded = self.thread_senders.is_some() && crate::input_thread::wanted(self.input_settings.as_ref());
        // From the thread back to the loop: once the thread has closed
        // every device (`Request::Stopped`), as logind gives each once.
        if !threaded && let Some(thread) = self.input_thread.take() {
            self.thread_keyboards.clear();
            self.thread_pointers.clear();
            self.palm_kind = None;
            if thread.send(crate::input_thread::Command::Quit) {
                self.input_thread_stopping = true;
                info!("libinput back to the loop, once the input thread has let go of the devices");
                return;
            }
        }
        // On the input thread: there, or there again (from the loop).
        if threaded && let Some((events, requests)) = self.thread_senders.clone() {
            if let Some((_, token)) = self.libinput.take() {
                self.loop_handle.remove(token);
                self.keyboards.clear();
                self.pointers.clear();
                self.palm_kind = None;
            }
            let touchpad = self.input_settings.as_ref().map(|s| s.touchpad.clone()).unwrap_or_default();
            self.touch_filter = crate::touch_filter::install(&touchpad);
            let plugins = self.touch_filter.is_some();
            match &self.input_thread {
                // (The thread says when its devices are gone: in order.)
                Some(thread) => {
                    thread.send(crate::input_thread::Command::Restart { plugins });
                }
                None => match crate::input_thread::spawn(self.seat(), plugins, self.input_settings.clone(), requests, self.pads_opened.clone(), events) {
                    Ok(thread) => self.input_thread = Some(thread),
                    Err(e) => {
                        error!(%e, "the input thread didn't start: libinput on the loop");
                        self.thread_senders = None;
                        return self.start_libinput();
                    }
                },
            }
            return;
        }
        if let Some((_, token)) = self.libinput.take() {
            self.loop_handle.remove(token);
            // They went with the old context, and come back as added.
            self.keyboards.clear();
            self.pointers.clear();
            self.palm_kind = None;
        }
        let context = Libinput::new_with_udev(crate::contacts::Interface::new(self.session.clone(), self.pads_opened.clone()));
        let touchpad = self.input_settings.as_ref().map(|s| s.touchpad.clone()).unwrap_or_default();
        self.touch_filter = crate::touch_filter::install(&touchpad);
        if self.touch_filter.is_some() {
            context.plugin_system_append_path(&crate::touch_filter::dir().to_string_lossy());
        }
        context.plugin_system_append_default_paths();
        if let Err(e) = context.plugin_system_load_plugins(smithay::reexports::input::PluginSystemFlags::empty()) {
            warn!(%e, "libinput plugins not loaded");
        }
        let mut seat_context = context.clone();
        if seat_context.udev_assign_seat(&self.seat()).is_err() {
            error!("libinput could not take the seat");
        }
        let backend = LibinputInputBackend::new(context.clone());
        match self.loop_handle.insert_source(backend, |event, _, data| on_input_event(data, event)) {
            Ok(token) => self.libinput = Some((context, token)),
            Err(e) => error!(%e, "could not watch libinput"),
        }
        info!(touch_filter = self.touch_filter.is_some(), "libinput started");
    }
}

/// A pad libinput opened: watched (on the loop, woken when it reports,
/// as libinput is) for its contacts, said to whoever asks; or closed: no
/// longer.
fn watch_pad(state: &mut AnvilState<UdevData>, pad: crate::contacts::Pad) {
    use smithay::reexports::calloop::{Interest, Mode, PostAction, generic::Generic};
    match pad {
        crate::contacts::Pad::Opened(path, fd) => {
            let Some(mut watch) = crate::contacts::Watch::new(&fd) else { return };
            let source = Generic::new(fd, Interest::READ, Mode::Level);
            let token = state.backend_data.loop_handle.insert_source(source, move |ready, fd, state| {
                // Revoked (the session paused): its close comes next.
                if ready.error {
                    return Ok(PostAction::Remove);
                }
                if state.ipc.wanted(olo_protocol::EventKind::TouchContacts)
                    && let Some((contacts, button)) = watch.changed(fd)
                {
                    state.ipc.broadcast(olo_protocol::Event::TouchContacts {
                        pad: watch.axes.clone(),
                        time_us: crate::contacts::now_us(),
                        contacts,
                        since_key_us: crate::contacts::since_key_us(),
                        button,
                    });
                }
                Ok(PostAction::Continue)
            });
            match token {
                Ok(token) => {
                    if let Some(old) = state.backend_data.pad_watches.insert(path, token) {
                        state.backend_data.loop_handle.remove(old);
                    }
                }
                Err(e) => warn!(%e, "a touchpad's contacts can't be watched"),
            }
        }
        crate::contacts::Pad::Closed(path) => {
            if let Some(token) = state.backend_data.pad_watches.remove(&path) {
                state.backend_data.loop_handle.remove(token);
            }
        }
    }
}

/// Preferences needs the full device details. Reuse that snapshot for
/// Activity's frame reports so they never open sysfs or udev files.
fn input_devices_changed(data: &mut AnvilState<UdevData>) {
    let devices = data.backend_data.input_devices();
    data.backend_data.palm_kind = crate::touch_filter::kind_among(&devices);
    data.ipc.broadcast(olo_protocol::Event::InputDevicesChanged { devices });
}

/// An event from libinput: keep track of the devices, then handle it.
fn on_input_event(data: &mut AnvilState<UdevData>, mut event: InputEvent<LibinputInputBackend>) {
    let dh = data.backend_data.dh.clone();
    if let InputEvent::DeviceAdded { device } = &mut event {
        if device.has_capability(DeviceCapability::Keyboard) {
            if let Some(led_state) = data.seat.get_keyboard().map(|keyboard| keyboard.led_state()) {
                device.led_update(led_state.into());
            }
            data.backend_data.keyboards.push(device.clone());
            // (Preferences ▸ Keyboard follows the keyboards too.)
            if !device.has_capability(DeviceCapability::Pointer) {
                input_devices_changed(data);
            }
        }
        if device.has_capability(DeviceCapability::Pointer) {
            if let Some(settings) = &data.backend_data.input_settings {
                configure_pointer(device, settings);
            }
            data.backend_data.pointers.push(device.clone());
            input_devices_changed(data);
        }
    } else if let InputEvent::DeviceRemoved { ref device } = event {
        let keyboards = data.backend_data.keyboards.len();
        data.backend_data.keyboards.retain(|item| item != device);
        if data.backend_data.keyboards.len() != keyboards && !device.has_capability(DeviceCapability::Pointer) {
            input_devices_changed(data);
        }
        let pointers = data.backend_data.pointers.len();
        data.backend_data.pointers.retain(|item| item != device);
        if data.backend_data.pointers.len() != pointers {
            input_devices_changed(data);
        }
    }
    note_touch(&mut data.backend_data.touch, &event);
    data.process_input_event(&dh, event)
}

/// The input thread's events: keep track of the devices, handle them as
/// libinput's own are, then tell the thread where the pointer is now.
fn on_thread_input(data: &mut AnvilState<UdevData>, items: Vec<crate::input_thread::Item>) {
    use crate::input_thread::Item;
    use smithay::backend::input::DeviceCapability as C;
    let dh = data.backend_data.dh.clone();
    let mut handled = None;
    for item in items {
        let (seq, event) = match item {
            Item::Restarted => {
                data.backend_data.thread_keyboards.clear();
                data.backend_data.thread_pointers.clear();
                data.backend_data.palm_kind = None;
                data.touch_input_restarted();
                continue;
            }
            Item::Event(seq, event) => (seq, event),
        };
        let devices = data.backend_data.thread_keyboards.len() + data.backend_data.thread_pointers.len();
        match &event {
            InputEvent::DeviceAdded { device } => {
                if device.has(C::Keyboard) {
                    data.backend_data.thread_keyboards.push(device.clone());
                    // Its lights as the others' (the thread lights them all).
                    if let (Some(keyboard), Some(thread)) = (data.seat.get_keyboard(), &data.backend_data.input_thread) {
                        thread.send(crate::input_thread::Command::Leds(keyboard.led_state().into()));
                    }
                }
                if device.has(C::Pointer) {
                    data.backend_data.thread_pointers.push(device.clone());
                }
            }
            InputEvent::DeviceRemoved { device } => {
                data.backend_data.thread_keyboards.retain(|d| d != device);
                data.backend_data.thread_pointers.retain(|d| d != device);
            }
            _ => {}
        }
        // (Preferences ▸ Keyboard and ▸ Touchpad & Mouse follow them.)
        if data.backend_data.thread_keyboards.len() + data.backend_data.thread_pointers.len() != devices {
            input_devices_changed(data);
        }
        note_thread_touch(&mut data.backend_data.touch, &event);
        data.process_input_event(&dh, event);
        handled = Some(seq);
    }
    if let Some(seq) = handled {
        tell_input_thread(data, Some(seq));
    }
}

/// The input thread told where the pointer is (after event `handled`), on
/// which screens, and that it mustn't move it when only the loop may (a
/// window holds it, a finger is the pointer, a drag shows its icon).
fn tell_input_thread(data: &mut AnvilState<UdevData>, handled: Option<u64>) {
    let Some(thread) = &data.backend_data.input_thread else { return };
    let mut view = thread.view.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(seq) = handled {
        view.handled = seq;
    }
    view.pointer = data.pointer.current_location();
    let screens = || data.space.outputs().filter_map(|o| data.space.output_geometry(o));
    if !screens().eq(view.screens.iter().copied()) {
        view.screens = screens().collect();
    }
    if data.pointer_constrained || data.touch_hides_pointer || data.dnd_icon.is_some() || data.remote_desktop.holds() {
        view.plane = None;
    }
    // (Holding the cursor while the loop was held: it can let go now.)
    if handled.is_some() && view.taken {
        drop(view);
        thread.send(crate::input_thread::Command::Look);
    }
}

/// `note_touch` for the input thread's events.
fn note_thread_touch(track: &mut crate::touch_health::Track, event: &InputEvent<crate::input_thread::Threaded>) {
    use smithay::backend::input::Event as _;
    let (device, at) = match event {
        InputEvent::PointerMotion { event } => (&event.device, event.time()),
        InputEvent::PointerAxis { event } => (&event.device, event.time()),
        InputEvent::GestureSwipeUpdate { event } => (&event.device, event.time()),
        InputEvent::GesturePinchUpdate { event } => (&event.device, event.time()),
        _ => return,
    };
    if device.tap_fingers > 0 {
        track.note(crate::contacts::now_us(), at.micros());
    }
}

/// A touchpad's report (what libinput made of its frame, after Olo's
/// touch filter): how long it took to get here. Skip button events in
/// both input paths. A tap can carry the time the finger first touched
/// the pad, so the interval includes the tap itself (see `event_time`).
fn note_touch(track: &mut crate::touch_health::Track, event: &InputEvent<LibinputInputBackend>) {
    use smithay::backend::input::Event as _;
    let (device, at) = match event {
        InputEvent::PointerMotion { event } => (event.device(), event.time()),
        InputEvent::PointerAxis { event } => (event.device(), event.time()),
        InputEvent::GestureSwipeUpdate { event } => (event.device(), event.time()),
        InputEvent::GesturePinchUpdate { event } => (event.device(), event.time()),
        _ => return,
    };
    // (Touchpads tap; mice don't.)
    if device.config_tap_finger_count() > 0 {
        track.note(crate::contacts::now_us(), at.micros());
    }
}

/// What Preferences shows of a pointing device.
fn device_info(device: &crate::input_thread::DevInfo) -> olo_protocol::touchpad::InputDeviceInfo {
    use olo_protocol::touchpad::{DeviceKind, InputDeviceInfo};
    let touchpad = device.tap_fingers > 0;
    let kind = DeviceKind::detect(&device.name, device.vendor, device.product, touchpad);
    let pressure = touchpad && abs_capable(&device.sysname, 0x3a);
    let driver_click = matches!(kind, DeviceKind::AppleMtp).then(|| {
        let param = |name: &str| std::fs::read_to_string(format!("/sys/module/hid_magicmouse/parameters/{name}")).ok()?.trim().parse::<u32>().ok();
        Some((param("haptic_press_threshold")?, param("haptic_release_threshold")?))
    });
    let (bus, dpi, may_sleep) = device_facts(&device.sysname);
    let pointing_stick = pointing_stick(&device.name, device.scroll_on_button, &device.sysname);
    InputDeviceInfo {
        name: device.name.clone(),
        kind,
        size_mm: device.size,
        pressure,
        recommended: kind.recommended().to_owned(),
        driver_click: driver_click.flatten(),
        vendor: device.vendor,
        product: device.product,
        bus,
        dpi,
        may_sleep,
        pointing_stick,
    }
}

/// Whether `device` is a pointing stick (a TrackPoint): named so, or
/// libinput scrolls it on a held button as it does its own; or the PS/2
/// mouse on a ThinkPad's keyboard controller, which is its TrackPoint
/// when the kernel didn't know it as one (the P1 Gen 9's comes as "PS/2
/// Logitech Mouse"). Read from sysfs when asked, never per event.
fn pointing_stick(name: &str, scroll_on_button: bool, sysname: &str) -> bool {
    if ["TrackPoint", "Pointing Stick", "PointingStick", "TPPS/2"].iter().any(|n| name.contains(n)) || scroll_on_button {
        return true;
    }
    let phys = std::fs::read_to_string(format!("/sys/class/input/{sysname}/device/phys")).unwrap_or_default();
    let thinkpad = std::fs::read_to_string("/sys/class/dmi/id/product_version").unwrap_or_default().contains("ThinkPad");
    name.starts_with("PS/2 ") && phys.starts_with("isa0060/serio1") && thinkpad
}

/// What sysfs and udev's database say of input device `sysname`
/// (event8): how it's connected, its resolution in the hardware
/// database, and whether its USB device (a receiver's) may be put to
/// sleep. Read when asked (Preferences), never per event.
fn device_facts(sysname: &str) -> (String, Option<u32>, bool) {
    let read = |p: &std::path::Path| std::fs::read_to_string(p).ok().map(|s| s.trim().to_owned());
    let dir = std::path::PathBuf::from(format!("/sys/class/input/{sysname}/device"));
    // linux/input.h's BUS_*.
    let bus = match read(&dir.join("id/bustype")).and_then(|b| u32::from_str_radix(&b, 16).ok()) {
        Some(0x03) => "usb",
        Some(0x05) => "bluetooth",
        Some(0x06) => "virtual",
        Some(0x18) => "i2c",
        Some(0x19) => "host",
        Some(0x1c) => "spi",
        _ => "",
    };
    let dpi = read(std::path::Path::new(&format!("/sys/class/input/{sysname}/dev")))
        .and_then(|dev| std::fs::read_to_string(format!("/run/udev/data/c{dev}")).ok())
        .and_then(|db| db.lines().find_map(|l| l.strip_prefix("E:MOUSE_DPI=").map(mouse_dpi)))
        .flatten();
    let may_sleep = bus == "usb"
        && std::fs::canonicalize(&dir)
            .ok()
            .and_then(|d| d.ancestors().find(|a| a.join("idVendor").is_file() && a.join("power/control").is_file()).map(|a| a.join("power/control")))
            .and_then(|c| read(&c))
            .is_some_and(|c| c != "on");
    (bus.to_owned(), dpi, may_sleep)
}

/// The default resolution in a `MOUSE_DPI` value: "800@1000", or a list
/// with the default starred ("400 *800 1600@1000").
fn mouse_dpi(value: &str) -> Option<u32> {
    let words: Vec<&str> = value.split_whitespace().collect();
    let word = words.iter().find(|w| w.starts_with('*')).or(words.first())?;
    word.trim_start_matches('*').split('@').next()?.parse().ok()
}

/// Whether input device `sysname` (event1) reports absolute axis `code`.
fn abs_capable(sysname: &str, code: u32) -> bool {
    let Ok(caps) = std::fs::read_to_string(format!("/sys/class/input/{sysname}/device/capabilities/abs")) else { return false };
    // Hex words, most significant first, each 64 bits wide.
    let words: Vec<u64> = caps.split_whitespace().rev().filter_map(|w| u64::from_str_radix(w, 16).ok()).collect();
    words.get(code as usize / 64).is_some_and(|w| w & (1 << (code % 64)) != 0)
}

impl Backend for UdevData {
    fn external_connector_connected(&self) -> bool {
        self.backends.values().any(|backend| {
            backend
                .drm_scanner
                .connectors()
                .values()
                .any(|info| info.state() == connector::State::Connected && crate::power::is_outside_connector(&format!("{}-{}", info.interface().as_str(), info.interface_id())))
        })
    }

    fn dmabuf_gate(&self, dmabuf: &Dmabuf) -> Option<crate::dmabuf_check::Gate> {
        self.dmabuf_checks.as_ref()?.gate(dmabuf)
    }
    fn buffer_gone(&self) {
        if let Some(checks) = &self.dmabuf_checks {
            checks.gone();
        }
    }
    const HAS_RELATIVE_MOTION: bool = true;
    const HAS_GESTURES: bool = true;
    const IS_SESSION: bool = true;
    fn has_the_seat(&self) -> bool {
        self.session.is_active() && test_seat().is_none()
    }
    /// (A display of a GPU on the session's seat; never a test seat's,
    /// whose virtual display vkms draws in software.)
    fn output_local(&self, output: &Output) -> bool {
        test_seat().is_none() && output.user_data().get::<UdevOutputId>().and_then(|id| self.backends.get(&id.device_id)).is_some_and(|device| !device.software)
    }
    fn output_on(&self, output: &Output) -> bool {
        !self.outputs_off.contains(&output.name())
    }
    fn pointer_trace(&mut self, output: &str) -> Vec<olo_protocol::PointerFrame> {
        self.backends.values_mut().flat_map(|b| b.surfaces.values_mut()).find(|s| s.output.name() == output).map(|s| s.pacing.pointer.iter().cloned().collect()).unwrap_or_default()
    }
    fn frames(&mut self) -> Vec<olo_protocol::DisplayFrames> {
        self.backends.values_mut().flat_map(|b| b.surfaces.values_mut()).map(|s| s.pacing.stats(&s.output.name(), s.output.current_mode().map_or(0, |m| m.refresh.max(0) as u32), s.asleep)).collect()
    }
    fn touch_health(&self) -> olo_protocol::TouchHealth {
        let mut h = self.touch.health(crate::contacts::now_us());
        h.filter = self.touch_filter.is_some();
        h.model = self.touch_filter.as_deref().is_some_and(|p| p.contains("palm_model = "));
        h
    }

    fn seat_name(&self) -> String {
        self.seat()
    }

    fn reset_buffers(&mut self, output: &Output) {
        if let Some(id) = output.user_data().get::<UdevOutputId>()
            && let Some(gpu) = self.backends.get_mut(&id.device_id)
            && let Some(surface) = gpu.surfaces.get_mut(&id.crtc)
        {
            surface.drm_output.reset_buffers();
        }
    }

    fn wake(&mut self, outputs: Option<&[Output]>) {
        remote_screen::wake(self, outputs);
        let now = Instant::now();
        let mut due = Vec::new();
        for (node, gpu) in &mut self.backends {
            if !gpu.drm_output_manager.device().is_active() {
                continue;
            }
            for (crtc, s) in &mut gpu.surfaces {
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
                if let Some(t) = s.retest.take() {
                    cancel_look(&self.loop_handle, t, now);
                }
                // A resting display has no frame on its way: it looks now,
                // but no sooner than a frame after its last look (a storm
                // of wakes, the pointer moving, stays a look a frame).
                let frame = s.output.current_mode().map_or(Duration::from_millis(16), |m| Duration::from_secs_f64(1_000f64 / m.refresh as f64));
                let at = s.last_look.map_or(now, |l| (l + frame).max(now));
                // For the display's next vblank after it, as a look
                // after a frame is (what clients are told the frame is for).
                let target = s.last_presentation_time.map(|last| {
                    let since: Duration = Time::elapsed(&last, smithay::utils::Clock::<Monotonic>::new().now()) + (at - now);
                    let frames = (since.as_secs_f64() / frame.as_secs_f64()).ceil().max(1.0) as u32;
                    last + frame * frames
                });
                due.push((*node, *crtc, at, target));
            }
        }
        for (node, crtc, at, target) in due {
            let token = schedule_look(&self.loop_handle, node, crtc, Timer::from_deadline(at), target);
            if let Some(s) = self.backends.get_mut(&node).and_then(|b| b.surfaces.get_mut(&crtc)) {
                s.retest = token;
            }
        }
    }

    fn early_import(&mut self, surface: &wl_surface::WlSurface) {
        if let Err(err) = self.gpus.early_import(self.primary_gpu, surface) {
            warn!("Early buffer import failed: {}", err);
        }
    }

    fn update_led_state(&mut self, led_state: LedState) {
        if let Some(thread) = &self.input_thread {
            thread.send(crate::input_thread::Command::Leds(led_state.into()));
            return;
        }
        for keyboard in self.keyboards.iter_mut() {
            keyboard.led_update(led_state.into());
        }
    }

    fn add_remote_output(&mut self, output: &Output) -> Result<(), String> {
        let mode = output.current_mode().ok_or("no mode")?;
        let target = remote_screen::texture(self, (mode.size.w, mode.size.h))?;
        remote_screen::stop(self);
        self.remote = Some(remote_screen::RemoteScreen::new(output, target));
        remote_screen::wake(self, None);
        Ok(())
    }

    fn resize_remote_output(&mut self, output: &Output, size: (i32, i32)) -> Result<(), String> {
        if self.remote.as_ref().is_none_or(|r| r.output() != output) {
            return Ok(());
        }
        let target = remote_screen::texture(self, size)?;
        if let Some(remote) = self.remote.as_mut() {
            remote.resized(target);
        }
        remote_screen::wake(self, Some(std::slice::from_ref(output)));
        Ok(())
    }

    fn remove_remote_output(&mut self, output: &Output) {
        if self.remote.as_ref().is_some_and(|r| r.output() == output) {
            remote_screen::stop(self);
        }
    }

    fn set_displays_on(&mut self, on: bool) {
        if self.displays_off != on {
            return;
        }
        self.displays_off = !on;
        if on {
            // The next frame on each turns it back on.
            for &node in self.backends.keys() {
                self.loop_handle.insert_idle(move |state| state.wake_outputs(node));
            }
            info!("displays on");
            return;
        }
        for backend in self.backends.values_mut() {
            for surface in backend.surfaces.values_mut() {
                if let Err(e) = surface.drm_output.with_compositor(|c| c.clear()) {
                    warn!(?e, "couldn't turn a display off");
                }
            }
        }
        if let Some(thread) = &self.input_thread {
            thread.view.lock().unwrap_or_else(|e| e.into_inner()).plane = None;
        }
        info!("displays off");
    }

    fn set_output_on(&mut self, output: &Output, on: bool) -> bool {
        let name = output.name();
        // (As it is already.)
        if on != self.outputs_off.contains(&name) {
            return true;
        }
        let Some(id) = output.user_data().get::<UdevOutputId>().copied() else { return on };
        if on {
            self.outputs_off.remove(&name);
            // The next frame on it turns it back on, as after the
            // displays slept.
            self.loop_handle.insert_idle(move |state| state.render(id.device_id, Some(id.crtc), state.clock.now()));
            info!(name, "display on");
            return true;
        }
        // Dark only once its picture is cleared: until then it is drawn
        // on as before (the lock screen covers it, if locked), never left
        // showing its last frame as if it were off.
        let Some(surface) = self.backends.get_mut(&id.device_id).and_then(|b| b.surfaces.get_mut(&id.crtc)) else { return false };
        if let Err(e) = surface.drm_output.with_compositor(|c| c.clear()) {
            warn!(?e, name, "couldn't turn the display off");
            return false;
        }
        self.outputs_off.insert(name.clone());
        if let Some(thread) = &self.input_thread {
            thread.view.lock().unwrap_or_else(|e| e.into_inner()).plane = None;
        }
        info!(name, "display off");
        true
    }

    fn set_white_point(&mut self, gains: [f64; 3]) {
        self.white_point = gains;
        for backend in self.backends.values() {
            for crtc in backend.surfaces.keys() {
                set_gamma(backend, *crtc, gains);
            }
        }
    }

    fn apply_input_settings(&mut self, settings: &olo_protocol::Settings) {
        self.input_settings = Some(settings.clone());
        // The touch filter is read when libinput starts: start it again,
        // once a slider has settled and nothing is held (the new context
        // would never send the release of a button the old one pressed);
        // so too when it moves to its own thread or back.
        let moved = self.thread_senders.is_some() && crate::input_thread::wanted(Some(settings)) != self.input_thread.is_some();
        if (self.libinput.is_some() || self.input_thread.is_some()) && (crate::touch_filter::render(&settings.touchpad) != self.touch_filter || moved) {
            self.filter_restart += 1;
            let generation = self.filter_restart;
            let _ = self.loop_handle.insert_source(Timer::from_duration(Duration::from_millis(400)), move |_, _, data| {
                if data.backend_data.filter_restart != generation {
                    return TimeoutAction::Drop;
                }
                let held = data.seat.get_pointer().is_some_and(|p| p.is_grabbed()) || data.seat.get_keyboard().is_some_and(|k| !k.pressed_keys().is_empty());
                if held || !data.backend_data.session.is_active() {
                    return TimeoutAction::ToDuration(Duration::from_millis(200));
                }
                data.backend_data.start_libinput();
                TimeoutAction::Drop
            });
        }
        if let Some(thread) = &self.input_thread {
            thread.send(crate::input_thread::Command::Configure(Box::new(settings.clone())));
        }
        for device in self.pointers.iter_mut() {
            configure_pointer(device, settings);
        }
    }

    fn input_devices(&self) -> Vec<olo_protocol::touchpad::InputDeviceInfo> {
        if self.input_thread.is_some() {
            return self.thread_pointers.iter().map(|d| device_info(d)).collect();
        }
        self.pointers.iter().map(|d| device_info(&crate::input_thread::DevInfo::of(d, 0))).collect()
    }

    fn palm_kind(&self) -> Option<olo_palm::Kind> {
        self.palm_kind
    }

    fn render_node(&self) -> Option<std::path::PathBuf> {
        self.primary_gpu.dev_path_with_type(NodeType::Render).or_else(|| self.primary_gpu.dev_path())
    }

    fn queue_priorities(&self) -> Vec<(std::path::PathBuf, u8)> {
        self.backends.iter().filter_map(|(node, backend)| Some((node.dev_path()?, backend.queue_priority?))).collect()
    }

    fn keyboards(&self) -> Vec<(String, bool)> {
        // (KEY_A: a keyboard to type on; not a security key typing its
        // codes. Apple's row: its bus read when asked, never per key.)
        let sys = std::path::Path::new("/sys");
        let mut names: Vec<(String, bool)> = if self.input_thread.is_some() {
            self.thread_keyboards
                .iter()
                .filter(|d| d.has_key_a && !olo_protocol::keyboards::security_key(&d.name, d.vendor))
                .map(|d| (d.name.clone(), crate::apple_keys::has_apple_row(sys, &d.sysname, (d.product, d.vendor))))
                .collect()
        } else {
            self.keyboards
                .iter()
                .filter(|d| d.keyboard_has_key(30) == Ok(true) && !olo_protocol::keyboards::security_key(&d.name(), d.id_vendor()))
                .map(|d| (d.name().to_string(), crate::apple_keys::has_apple_row(sys, d.sysname(), (d.id_product(), d.id_vendor()))))
                .collect()
        };
        // (Two of a name: one with the row says so.)
        names.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        names.dedup_by(|a, b| a.0 == b.0);
        names
    }

    fn vrr(&self, output: &Output) -> Option<bool> {
        use smithay::backend::drm::VrrSupport;
        let id = output.user_data().get::<UdevOutputId>()?;
        let surface = self.backends.get(&id.device_id)?.surfaces.get(&id.crtc)?;
        surface.drm_output.with_compositor(|c| {
            let conn = c.current_connectors().into_iter().next()?;
            match c.vrr_supported(conn) {
                Ok(VrrSupport::Supported | VrrSupport::RequiresModeset) => Some(c.vrr_enabled()),
                _ => None,
            }
        })
    }

    fn color_changed(&mut self, output: &Output) -> Result<(), String> {
        let Some(id) = output.user_data().get::<UdevOutputId>().cloned() else { return Ok(()) };
        let Some(backend) = self.backends.get_mut(&id.device_id) else { return Ok(()) };
        let Some(surface) = backend.surfaces.get_mut(&id.crtc) else { return Ok(()) };
        // Every pixel again, in the new colours.
        // (HDR's blending buffer too: what's in it was composed for the
        // colours before.)
        surface.drm_output.reset_buffers();
        surface.hdr = None;
        surface.color_pending = true;
        let set = set_connector_color(backend, id.crtc);
        // Night light's ramp for the signal it now takes (PQ or not).
        set_gamma(backend, id.crtc, self.white_point);
        // Its next frame now (turning it on again, if HDR's change took it
        // off).
        let (node, crtc) = (id.device_id, id.crtc);
        self.loop_handle.insert_idle(move |state| state.render(node, Some(crtc), state.clock.now()));
        set
    }

    fn sdr_white_changed(&mut self, output: &Output) -> Result<(), String> {
        // The signal, the connector and night light's ramp are as they
        // were: the blending buffer composed whole again (HDR content's
        // light in it is counted in SDR's white) and so every pixel
        // encoded again. Nothing made anew: dragging the slider did all of
        // `color_changed` some 30 times a second (the 51 MB blending buffer
        // and the display's buffers made again each time) and the
        // ThinkPad's OLED went dark (Ben, 2026-11-05).
        let Some(id) = output.user_data().get::<UdevOutputId>().cloned() else { return Ok(()) };
        let Some(surface) = self.backends.get_mut(&id.device_id).and_then(|b| b.surfaces.get_mut(&id.crtc)) else { return Ok(()) };
        match surface.hdr.as_mut() {
            Some(hdr) => hdr.compose_whole(),
            None => return self.color_changed(output),
        }
        let (node, crtc) = (id.device_id, id.crtc);
        self.loop_handle.insert_idle(move |state| state.render(node, Some(crtc), state.clock.now()));
        Ok(())
    }

    fn set_vrr(&mut self, output: &Output, on: bool) -> Result<(), String> {
        let id = output.user_data().get::<UdevOutputId>().ok_or("not a DRM output")?;
        let surface = self.backends.get(&id.device_id).and_then(|d| d.surfaces.get(&id.crtc)).ok_or("its CRTC is gone")?;
        // (Without a modeset where the driver can, else with the next
        // frame's.)
        surface.drm_output.with_compositor(|c| c.use_vrr(on)).map_err(|e| e.to_string())?;
        info!(output = output.name(), on, "variable refresh rate");
        self.wake(Some(std::slice::from_ref(output)));
        Ok(())
    }

    fn set_mode(&mut self, output: &Output, mode: WlMode) -> Result<(), String> {
        let id = output.user_data().get::<UdevOutputId>().ok_or("not a DRM output")?;
        let primary = self.primary_gpu;
        let device = self.backends.get_mut(&id.device_id).ok_or("its GPU is gone")?;
        let render_node = device.render_node.unwrap_or(primary);
        let frames = fallback_frames(self.displays_off, &self.outputs_off, device.surfaces.iter().map(|(&id, surface)| (id, &surface.output)));
        let surface = device.surfaces.get_mut(&id.crtc).ok_or("its CRTC is gone")?;
        let drm_mode = surface.drm_modes.find(mode).ok_or("the display doesn't offer that mode")?;
        let mut renderer = self.gpus.single_renderer(&render_node).map_err(|e| e.to_string())?;
        surface.drm_output.use_mode(drm_mode, &mut renderer, &frames).map_err(|e| e.to_string())?;
        surface.drm_modes.committed(output, mode);
        info!(output = output.name(), ?mode, "mode changed");
        Ok(())
    }

    fn output_configuration_committed(state: &mut AnvilState<Self>, output: &Output, previous: WlMode, was_on: bool) -> bool {
        state.reconcile_tile_mode(output, previous, was_on)
    }
}

/// A connector's EDID, from its DRM property.
fn edid_blob(drm: &impl smithay::reexports::drm::control::Device, connector: connector::Handle) -> Option<Vec<u8>> {
    let props = drm.get_properties(connector).ok()?;
    let (ids, values) = props.as_props_and_values();
    let blob = ids.iter().zip(values).find_map(|(id, v)| (drm.get_property(*id).ok()?.name().to_bytes() == b"EDID").then_some(*v))?;
    (blob != 0).then(|| drm.get_property_blob(blob).ok()).flatten().filter(|b| b.len() >= 128)
}

/// A connector's property by name: its handle, its value now, and (for
/// an enum) its values by name.
fn connector_prop(
    drm: &impl smithay::reexports::drm::control::Device,
    connector: connector::Handle,
    name: &[u8],
) -> Option<(smithay::reexports::drm::control::property::Handle, u64, Vec<(String, u64)>)> {
    use smithay::reexports::drm::control::property::ValueType;
    let props = drm.get_properties(connector).ok()?;
    let (ids, values) = props.as_props_and_values();
    ids.iter().zip(values).find_map(|(id, v)| {
        let info = drm.get_property(*id).ok()?;
        (info.name().to_bytes() == name).then(|| {
            let names = match info.value_type() {
                ValueType::Enum(e) => e.values().1.iter().map(|v| (v.name().to_string_lossy().into_owned(), v.value())).collect(),
                _ => Vec::new(),
            };
            (*id, *v, names)
        })
    })
}

/// Whether a connector takes HDR's metadata and BT.2020's colorimetry.
fn connector_takes_hdr(drm: &impl smithay::reexports::drm::control::Device, connector: connector::Handle) -> bool {
    connector_prop(drm, connector, b"HDR_OUTPUT_METADATA").is_some() && connector_prop(drm, connector, b"Colorspace").is_some_and(|(_, _, names)| names.iter().any(|(n, _)| n == "BT2020_RGB"))
}

/// Set a screen's connector for how its display is drawn (`color`): in
/// HDR, PQ metadata (the display's own primaries and luminance) and
/// BT.2020 colorimetry; else neither. A modeset of its own commit, as
/// the kernel has it (the screen goes dark a moment, as HDR turns on or
/// off anywhere); refused while a flip is in flight, it's tried again at
/// vblank (`color_pending`). Nothing is committed when the connector
/// already is so.
fn set_connector_color(backend: &mut BackendData, crtc: crtc::Handle) -> Result<(), String> {
    use smithay::reexports::drm::control::{atomic::AtomicModeReq, property};
    let device = backend.drm_output_manager.device();
    let fd = device.device_fd().clone();
    let Some(surface) = backend.surfaces.get_mut(&crtc) else { return Ok(()) };
    surface.color_pending = false;
    let Some(conn) = surface.drm_output.with_compositor(|c| c.surface().current_connectors().into_iter().next()) else { return Ok(()) };
    let output = surface.output.clone();
    let hdr = matches!(crate::color::drawing(&output), crate::color::Drawing::Hdr { .. });
    let (Some((meta_prop, meta_now, _)), Some((space_prop, space_now, spaces))) = (connector_prop(&fd, conn, b"HDR_OUTPUT_METADATA"), connector_prop(&fd, conn, b"Colorspace")) else {
        return if hdr { Err("this display's connector takes no HDR metadata".into()) } else { Ok(()) };
    };
    let value = |name: &str| spaces.iter().find(|(n, _)| n == name).map(|(_, v)| *v);
    // (A panel sent its own colours says so with Default: `signal_primaries`.)
    let bt2020 = crate::color::of(&output).is_some_and(|c| crate::color::signal_is_bt2020(&c.display));
    let space = if hdr && bt2020 { value("BT2020_RGB").ok_or("this display's connector has no BT.2020")? } else { value("Default").unwrap_or(0) };
    if !hdr && meta_now == 0 && space_now == space {
        return Ok(());
    }
    // (A change: the display off first, so the next frame enables it whole.
    // Intel's driver switches an eDP panel's HDR decoding, and sets its
    // brightness, only as it enables the display: changed while on, the
    // ThinkPad's OLED kept decoding SDR from a PQ signal, then went dark
    // as HDR went off. As idle sleep does: `clear`, the next frame on.)
    let off = |surface: &mut SurfaceData| {
        if let Err(e) = surface.drm_output.with_compositor(|c| c.clear()) {
            warn!(?e, "couldn't turn the display off to change its HDR");
        }
        surface.drm_output.reset_buffers();
    };
    let meta = if hdr {
        let display = crate::color::of(&output).map(|c| c.display.clone()).unwrap_or_default();
        let bytes = crate::color::hdr_metadata(&display);
        // (The same metadata already there: nothing to do.)
        if meta_now != 0 && space_now == space && fd.get_property_blob(meta_now).is_ok_and(|b| b == bytes) {
            return Ok(());
        }
        off(surface);
        match fd.create_property_blob(&bytes) {
            Ok(property::Value::Blob(b)) => b,
            Ok(_) => return Err("no HDR metadata blob".into()),
            Err(e) => return Err(format!("HDR metadata blob: {e}")),
        }
    } else {
        off(surface);
        0
    };
    let mut req = AtomicModeReq::new();
    req.add_property(conn, meta_prop, property::Value::Blob(meta));
    req.add_property(conn, space_prop, property::Value::UnsignedRange(space));
    match fd.atomic_commit(smithay::reexports::drm::control::AtomicCommitFlags::ALLOW_MODESET, req) {
        Ok(()) => {
            let old = std::mem::replace(&mut surface.hdr_blob, meta);
            if old != 0 && old != meta {
                let _ = fd.destroy_property_blob(old);
            }
            info!(output = output.name(), hdr, "HDR signal (the display on again with the next frame)");
            Ok(())
        }
        Err(e) => {
            if meta != 0 {
                let _ = fd.destroy_property_blob(meta);
            }
            if e.kind() == std::io::ErrorKind::ResourceBusy {
                surface.color_pending = true;
                Ok(())
            } else {
                Err(format!("the display refused its HDR signal: {e}"))
            }
        }
    }
}

/// Load a CRTC's gamma ramps scaled by `gains` (night light).
fn set_gamma(backend: &BackendData, crtc: crtc::Handle, gains: [f64; 3]) {
    let device = backend.drm_output_manager.device();
    if !device.is_active() {
        return;
    }
    let fd = device.device_fd();
    let len = match fd.get_crtc(crtc) {
        Ok(info) => info.gamma_length() as usize,
        Err(e) => return warn!(?e, "no CRTC for night light"),
    };
    if len < 2 {
        return set_ctm(backend, crtc, gains, AtomicCommitFlags::NONBLOCK);
    }
    // (A display showing HDR takes PQ: its warmth scaled in light.)
    let hdr = backend.surfaces.get(&crtc).is_some_and(|s| matches!(crate::color::drawing(&s.output), crate::color::Drawing::Hdr { .. }));
    let [r, g, b] = if hdr { crate::night::ramps_pq(len, gains) } else { crate::night::ramps(len, gains) };
    if let Err(e) = fd.set_gamma(crtc, &r, &g, &b) {
        warn!(?e, "this display can't take a gamma ramp; night light is off");
    }
}

/// Night light on displays with no gamma ramp but a colour matrix (Apple's
/// display controller): a diagonal CTM scales the channels. It goes in an
/// atomic commit of its own, which mustn't block the compositor: when a
/// page flip is still in flight it is refused, and tried again at that
/// screen's next vblank (`retry_ctm`).
fn set_ctm(backend: &BackendData, crtc: crtc::Handle, gains: [f64; 3], flags: AtomicCommitFlags) {
    use smithay::reexports::drm::control::{atomic::AtomicModeReq, property};
    let device = backend.drm_output_manager.device();
    if !device.is_active() || !device.is_atomic() {
        return;
    }
    let fd = device.device_fd();
    let mut ctm = backend.ctm.borrow_mut();
    let state = ctm.entry(crtc).or_default();
    let prop = *state.prop.get_or_insert_with(|| {
        let props = fd.get_properties(crtc).ok()?;
        props.iter().map(|(p, _)| *p).find(|p| fd.get_property(*p).is_ok_and(|i| i.name().to_bytes() == b"CTM"))
    });
    let Some(prop) = prop else {
        state.pending = None;
        return;
    };
    let identity = gains.iter().all(|g| (g - 1.0).abs() < 1e-4);
    if identity && state.blob == 0 {
        state.pending = None;
        return;
    }
    let blob = if identity {
        0
    } else {
        match fd.create_property_blob(&crate::night::ctm(gains)) {
            Ok(property::Value::Blob(b)) => b,
            Ok(_) => return,
            Err(e) => return warn!(?e, "couldn't make a color matrix for night light"),
        }
    };
    let mut req = AtomicModeReq::new();
    req.add_property(crtc, prop, property::Value::Blob(blob));
    match fd.atomic_commit(flags, req) {
        Ok(()) => {
            let old = std::mem::replace(&mut state.blob, blob);
            if old != 0 {
                let _ = fd.destroy_property_blob(old);
            }
            state.pending = None;
        }
        Err(e) => {
            if blob != 0 {
                let _ = fd.destroy_property_blob(blob);
            }
            if e.kind() == std::io::ErrorKind::ResourceBusy {
                state.pending = Some(gains);
            } else {
                state.pending = None;
                warn!(?e, "this display can't take a color matrix; night light is off");
            }
        }
    }
}

/// A colour matrix refused while a flip was in flight, again (at vblank).
fn retry_ctm(backend: &BackendData, crtc: crtc::Handle) {
    let pending = backend.ctm.borrow().get(&crtc).and_then(|c| c.pending);
    if let Some(gains) = pending {
        set_ctm(backend, crtc, gains, AtomicCommitFlags::NONBLOCK);
    }
}

/// Night light's colour matrix on one screen.
#[derive(Default)]
struct Ctm {
    /// The CRTC's CTM property (`Some(None)`: it has none).
    prop: Option<Option<smithay::reexports::drm::control::property::Handle>>,
    /// The blob in use (0: none, the identity).
    blob: u64,
    /// Gains still to be set.
    pending: Option<[f64; 3]>,
}

/// Preferences ▸ Touchpad & Mouse into libinput: tapping, dragging, clicking,
/// scrolling, palm rejection while typing and speed for touchpads; speed
/// and acceleration for mice. Options a device lacks are skipped.
/// (Momentum and scrolling distance are app_server's own: `momentum.rs`,
/// `scroll.rs`; palm and hover filtering is `touch_filter`.)
pub(crate) fn configure_pointer(device: &mut smithay::reexports::input::Device, settings: &olo_protocol::Settings) {
    use smithay::reexports::input::{AccelProfile, ClickMethod, ClickfingerButtonMap, DragLockState, ScrollMethod, SendEventsMode, TapButtonMap, ThreeFingerDragState};
    let t = &settings.touchpad;
    let touchpad = device.config_tap_finger_count() > 0;
    let lrm = |map: &str| map != "lmr";
    if touchpad {
        let _ = device.config_tap_set_enabled(t.tap_to_click);
        let _ = device.config_tap_set_drag_enabled(t.tap_and_drag);
        let _ = device.config_tap_set_button_map(if lrm(&t.tap_button_map) { TapButtonMap::LeftRightMiddle } else { TapButtonMap::LeftMiddleRight });
        let _ = device.config_tap_set_drag_lock_enabled(match t.drag_lock.as_str() {
            "timeout" => DragLockState::EnabledTimeout,
            "sticky" => DragLockState::EnabledSticky,
            _ => DragLockState::Disabled,
        });
        if device.config_3fg_drag_get_finger_count() >= 3 {
            let _ = device.config_3fg_drag_set_enabled(match t.three_finger_drag {
                3 => ThreeFingerDragState::EnabledThreeFinger,
                4 => ThreeFingerDragState::EnabledFourFinger,
                _ => ThreeFingerDragState::Disabled,
            });
        }
        if device.config_dwt_is_available() {
            let _ = device.config_dwt_set_enabled(t.disable_while_typing);
            if t.dwt_timeout_ms > 0 {
                set_dwt_timeout(device, t.dwt_timeout_ms);
            }
        }
        if device.config_dwtp_is_available() {
            let _ = device.config_dwtp_set_enabled(t.dwtp);
        }
        let methods = device.config_click_methods();
        let method = if t.clickfinger { ClickMethod::Clickfinger } else { ClickMethod::ButtonAreas };
        if methods.contains(&method) {
            let _ = device.config_click_set_method(method);
        }
        let _ = device.config_click_clickfinger_set_button_map(if lrm(&t.clickfinger_button_map) { ClickfingerButtonMap::LeftRightMiddle } else { ClickfingerButtonMap::LeftMiddleRight });
        let scroll = if t.scroll_method == "edge" { ScrollMethod::Edge } else { ScrollMethod::TwoFinger };
        if device.config_scroll_methods().contains(&scroll) {
            let _ = device.config_scroll_set_method(scroll);
        }
        let modes = device.config_send_events_modes();
        if modes.contains(SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE) {
            let _ = device.config_send_events_set_mode(if t.off_with_mouse { SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE } else { SendEventsMode::ENABLED });
        }
    }
    // A pointing stick scrolls while its middle button is held (libinput
    // does so for those it knows; one the kernel took for a mouse, too).
    if !touchpad
        && pointing_stick(&device.name(), device.config_scroll_default_method() == Some(ScrollMethod::OnButtonDown), device.sysname())
        && device.config_scroll_methods().contains(&ScrollMethod::OnButtonDown)
    {
        let method = if t.pointing_stick_scroll { ScrollMethod::OnButtonDown } else { ScrollMethod::NoScroll };
        let _ = device.config_scroll_set_method(method);
        if t.pointing_stick_scroll {
            // (BTN_MIDDLE.)
            let _ = device.config_scroll_set_button(0x112);
        }
    }
    if device.config_middle_emulation_is_available() {
        let _ = device.config_middle_emulation_set_enabled(t.middle_emulation);
    }
    if device.config_left_handed_is_available() {
        let _ = device.config_left_handed_set(t.left_handed);
    }
    if device.config_scroll_has_natural_scroll() {
        // The touchpad's own way, or the mice's (a wheel and a pad often
        // scroll opposite ways).
        let _ = device.config_scroll_set_natural_scroll_enabled(if touchpad { t.natural_scroll } else { t.mouse_natural() });
    }
    if device.config_accel_is_available() {
        // A mouse: its own settings, its model's profile or the other
        // mice's (protocol mice.rs).
        let (speed, profile) = if touchpad { (t.speed, t.accel_profile.clone()) } else { olo_protocol::mice::effective(settings, &device.name(), device.id_vendor(), device.id_product()) };
        let _ = device.config_accel_set_speed(speed.clamp(-1.0, 1.0));
        let _ = device.config_accel_set_profile(if profile == "flat" { AccelProfile::Flat } else { AccelProfile::Adaptive });
    }
    info!(device = %device.name(), touchpad, "applied pointer settings");
}

/// How long after typing the touchpad stays ignored (libinput 1.31; looked
/// up at run time so an older libinput still works).
fn set_dwt_timeout(device: &mut smithay::reexports::input::Device, ms: u32) {
    use smithay::reexports::input::AsRaw;
    type SetTimeout = unsafe extern "C" fn(*mut smithay::reexports::input::ffi::libinput_device, u32) -> i32;
    static SET: std::sync::OnceLock<Option<SetTimeout>> = std::sync::OnceLock::new();
    let set = SET.get_or_init(|| {
        let name = c"libinput_device_config_dwt_set_timeout";
        let f = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        (!f.is_null()).then(|| unsafe { std::mem::transmute::<*mut libc::c_void, SetTimeout>(f) })
    });
    if let Some(set) = set {
        unsafe { set(device.as_raw_mut(), ms) };
    }
}

/// `--probe-gpus`: what each DRM device offers, as the session would
/// see it at start-up (diagnostics for new hardware). Opens the devices
/// unprivileged and leaves connectors alone, so it is safe beside a
/// running desktop.
pub fn probe_gpus() {
    let seat = std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into());
    println!("seat {seat}; boot GPU: {:?}", primary_gpu(&seat).ok().flatten());
    println!("chosen primary: {:?}", choose_primary_gpu(&seat));
    for path in all_gpus(&seat).unwrap_or_default() {
        println!("{}", path.display());
        let Ok(node) = DrmNode::from_path(&path) else {
            println!("  not a DRM node");
            continue;
        };
        println!("  render node: {:?}", node.node_with_type(NodeType::Render).and_then(|n| n.ok()));
        let file = match std::fs::OpenOptions::new().read(true).write(true).open(&path) {
            Ok(f) => f,
            Err(e) => {
                println!("  can't open: {e}");
                continue;
            }
        };
        let fd = DrmDeviceFd::new(DeviceFd::from(std::os::fd::OwnedFd::from(file)));
        match DrmDevice::new(fd.clone(), false) {
            Ok((drm, _)) => match drm.resource_handles() {
                Ok(r) => println!("  KMS: {} connectors, {} CRTCs", r.connectors().len(), r.crtcs().len()),
                Err(e) => println!("  KMS: no resources ({e})"),
            },
            Err(e) => println!("  KMS: {e}"),
        }
        match GbmDevice::new(fd) {
            Ok(gbm) => match unsafe { EGLDisplay::new(gbm) } {
                Ok(display) => {
                    match EGLDevice::device_for_display(&display) {
                        Ok(d) => println!("  EGL: software {}, render node {:?}", d.is_software(), d.try_get_render_node()),
                        Err(e) => println!("  EGL device: {e}"),
                    }
                    // What another GPU could share with it (a frame
                    // composed there, shown here): linear buffers it can
                    // render into, and import.
                    for code in [Fourcc::Argb8888, Fourcc::Abgr8888, Fourcc::Xrgb8888, Fourcc::Argb2101010, Fourcc::Abgr2101010] {
                        let linear = |set: &smithay::backend::allocator::format::FormatSet| set.iter().any(|f| f.code == code && f.modifier == Modifier::Linear);
                        let render = linear(display.dmabuf_render_formats());
                        let import = linear(display.dmabuf_texture_formats());
                        println!("  {code:?} linear: render {render}, import {import}; modifiers to render: {}", display.dmabuf_render_formats().iter().filter(|f| f.code == code).count());
                    }
                }
                Err(e) => println!("  EGL: {e}"),
            },
            Err(e) => println!("  GBM: {e}"),
        }
    }
}

/// `--probe-shared [FOLDER]`: a window's picture drawn by one GPU and
/// composed by another, as the session does for a window shown on a
/// display wired to a GPU its app doesn't draw with (a hybrid laptop:
/// apps draw with Intel's, the HDMI port is NVIDIA's). For each pair of
/// GPUs and a few sizes, a pattern is drawn into a buffer as an app's
/// would be, imported by the other GPU's renderer (`single_renderer`,
/// what `render_surface` composes with), drawn there, read back and
/// compared with what was drawn, pixel by pixel. It says what differs
/// and, given a folder, keeps both pictures there. It opens the devices
/// unprivileged and touches no display: safe beside a running desktop
/// (a sleeping GPU is awake for as long as it runs).
pub fn probe_shared(folder: Option<&str>, sizes: Option<&str>) {
    // (The sizes tried: a display's, two windows' and a small one's, of
    // which only the first two have rows a multiple of 64 bytes long; or
    // those given, "964x507,333x217".)
    let sizes: Vec<(u32, u32)> = match sizes {
        Some(given) => given.split(',').filter_map(|s| s.split_once('x')).filter_map(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))).filter(|(w, h)| *w >= 8 && *h >= 8).collect(),
        None => vec![(1920, 1080), (1408, 984), (964, 507), (333, 217)],
    };
    let seat = std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into());
    let mut gpus = GpuManager::new(GbmGlesBackend::with_factory(|display| {
        let context = EGLContext::new_with_priority(display, ContextPriority::High)?;
        let capabilities = unsafe { GlesRenderer::supported_capabilities(&context)? };
        Ok(unsafe { GlesRenderer::with_capabilities(context, capabilities)? })
    }))
    .unwrap();
    let mut cards: Vec<(DrmNode, GbmDevice<DrmDeviceFd>, String)> = Vec::new();
    for path in all_gpus(&seat).unwrap_or_default() {
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        let Ok(node) = DrmNode::from_path(&path) else { continue };
        let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(&path) else {
            println!("{name}: can't be opened");
            continue;
        };
        let Ok(gbm) = GbmDevice::new(DrmDeviceFd::new(DeviceFd::from(std::os::fd::OwnedFd::from(file)))) else { continue };
        let render = unsafe { EGLDisplay::new(gbm.clone()) }.ok().and_then(|display| {
            let device = EGLDevice::device_for_display(&display).ok()?;
            (!device.is_software()).then(|| device.try_get_render_node().ok().flatten().unwrap_or(node))
        });
        match render {
            Some(render) if gpus.as_mut().add_node(render, gbm.clone()).is_ok() => cards.push((render, gbm, name)),
            _ => println!("{name}: can't render"),
        }
    }
    let keep = folder.map(std::path::PathBuf::from);
    if let Some(keep) = &keep {
        let _ = std::fs::create_dir_all(keep);
    }
    for (from, from_gbm, from_name) in &cards {
        for (to, to_gbm, to_name) in &cards {
            println!("drawn by {from_name}, composed by {to_name}:");
            use shared_probe::Buffer;
            for (how, said_how) in [(Buffer::Its, "its own layout"), (Buffer::Linear, "linear"), (Buffer::LinearForComposer, "linear, for the composing GPU")] {
                // (A buffer for the composing GPU means something only
                // between two GPUs.)
                if how == Buffer::LinearForComposer && from == to {
                    continue;
                }
                for &(w, h) in &sizes {
                    let kept = keep.as_ref().map(|k| k.join(format!("{from_name}-to-{to_name}-{how:?}-{w}x{h}")));
                    match shared_probe::once(&mut gpus, (*from, from_gbm), (*to, to_gbm), w, h, how, kept.as_deref()) {
                        Ok(said) => println!("  {w} × {h}, {said_how}: {said}"),
                        Err(why) => println!("  {w} × {h}, {said_how}: couldn't be tried ({why})"),
                    }
                }
            }
        }
    }
}

/// The GPU to render with: the boot GPU's render node, or else the first
/// device that has a render node. (On Apple silicon there is no boot GPU,
/// and the display controller, apple-drm, is a DRM device that can't
/// render: asahi's node does that.)
fn choose_primary_gpu(seat: &str) -> Option<DrmNode> {
    if let Ok(var) = std::env::var("ANVIL_DRM_DEVICE") {
        return DrmNode::from_path(var).ok();
    }
    let render = |path: &Path| DrmNode::from_path(path).ok()?.node_with_type(NodeType::Render)?.ok();
    if let Some(node) = primary_gpu(seat).ok().flatten().and_then(|p| render(&p)) {
        return Some(node);
    }
    let all = all_gpus(seat).unwrap_or_default();
    all.iter().find_map(|p| render(p)).or_else(|| all.iter().find_map(|p| DrmNode::from_path(p).ok()))
}

#[derive(Debug, PartialEq, Eq)]
enum SeatActivationError {
    TimedOut,
    Loop(String),
}

enum SeatStartError<E> {
    Activation(SeatActivationError),
    Init(E),
}

/// LightDM starts the compositor before activating its login session.
/// Wait on `notifier` alone until `is_active()` becomes true so neither
/// Wayland clients nor IPC are dispatched before DRM, outputs, `wl_shm`
/// formats, `zwp_linux_dmabuf_v1`, and `syncobj` exist.
/// Returns `notifier` unregistered and ready for the main event loop.
fn wait_for_seat_activation<S>(notifier: S, mut is_active: impl FnMut() -> bool, timeout: Duration) -> Result<S, SeatActivationError>
where
    S: smithay::reexports::calloop::EventSource<Event = SessionEvent, Metadata = (), Ret = ()> + 'static,
    S::Error: std::fmt::Display,
{
    if is_active() {
        return Ok(notifier);
    }
    let mut wait_loop: EventLoop<'static, ()> = EventLoop::try_new().map_err(|e| SeatActivationError::Loop(e.to_string()))?;
    let dispatcher = smithay::reexports::calloop::Dispatcher::new(notifier, |_, &mut (), ()| {});
    let token = wait_loop.handle().register_dispatcher(dispatcher.clone()).map_err(|e| SeatActivationError::Loop(e.to_string()))?;
    let activate_by = Instant::now() + timeout;
    let mut result = Ok(());
    while !is_active() {
        let remaining = activate_by.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            result = Err(SeatActivationError::TimedOut);
            break;
        }
        if let Err(err) = wait_loop.dispatch(Some(remaining), &mut ()) {
            result = Err(SeatActivationError::Loop(err.to_string()));
            break;
        }
    }
    wait_loop.handle().remove(token);
    drop(wait_loop);
    let notifier = dispatcher.into_source_inner();
    result.map(|()| notifier)
}

/// Run the udev start-up sequence in order: wait for seat activation on
/// `notifier` alone, initialize compositor state, move `notifier` onto
/// the main event loop, and finish DRM/dmabuf initialization before the
/// main loop dispatches any client requests.
fn start_after_seat_activation<S, State, Init, OnSession, InitDrm, E>(
    event_loop: &mut EventLoop<'static, State>,
    notifier: S,
    is_active: impl FnMut() -> bool,
    timeout: Duration,
    init_state: Init,
    on_session: OnSession,
    init_drm: InitDrm,
) -> Result<State, SeatStartError<E>>
where
    S: smithay::reexports::calloop::EventSource<Event = SessionEvent, Metadata = (), Ret = ()> + 'static,
    S::Error: std::fmt::Display,
    State: 'static,
    Init: FnOnce(&mut EventLoop<'static, State>) -> Result<State, E>,
    OnSession: FnMut(SessionEvent, &mut (), &mut State) + 'static,
    InitDrm: FnOnce(&mut State) -> Result<(), E>,
{
    let notifier = wait_for_seat_activation(notifier, is_active, timeout).map_err(SeatStartError::Activation)?;
    let mut state = init_state(event_loop).map_err(SeatStartError::Init)?;
    event_loop.handle().insert_source(notifier, on_session).map_err(|e| SeatStartError::Activation(SeatActivationError::Loop(e.to_string())))?;
    init_drm(&mut state).map_err(SeatStartError::Init)?;
    Ok(state)
}

fn resumed_cards<'a, N: std::fmt::Debug, C: 'a>(cards: impl Iterator<Item = (N, &'a mut C)>, mut activate: impl FnMut(&mut C) -> Result<(), DrmError>) -> impl Iterator<Item = (N, &'a mut C)> {
    cards.filter_map(move |(node, card)| match activate(card) {
        Ok(()) => Some((node, card)),
        Err(err) => {
            warn!(?node, ?err, "Could not resume this display controller");
            None
        }
    })
}

/// A screenshot keeps the mapping from the GPU that copied its pixels.
/// The renderer is borrowed only while starting or finishing a batch.
pub(crate) struct ShotBatch<M> {
    context: smithay::backend::renderer::ErasedContextId,
    shots: Vec<crate::screenshot::Pending<M>>,
    fence: SyncPoint,
    watch: std::rc::Rc<std::cell::Cell<Option<RegistrationToken>>>,
    deadline: Instant,
}

impl<M> ShotBatch<M> {
    pub(crate) fn new<S: 'static, R: ExportMem<TextureMapping = M>>(handle: &LoopHandle<'static, S>, renderer: &R, shots: Vec<crate::screenshot::Pending<M>>, fence: SyncPoint) -> Self
    where
        R::TextureId: 'static,
    {
        let watch = watch_fence(handle, &fence);
        Self { context: renderer.context_id().erased(), shots, fence, watch, deadline: Instant::now() + Duration::from_secs(10) }
    }

    pub(crate) fn timeout(&self, idle: Duration) -> Duration {
        let left = self.deadline.saturating_duration_since(Instant::now());
        // As for screen sharing, check only a fence without a usable fd.
        idle.min(if self.watch.get().is_some() { left } else { left.min(Duration::from_millis(8)) })
    }

    pub(crate) fn ready(&self) -> bool {
        (self.watch.get().is_none() && self.fence.is_reached()) || Instant::now() >= self.deadline
    }

    fn failed<S: 'static>(self, handle: &LoopHandle<'static, S>, ipc: &mut crate::ipc::IpcState, why: &str) {
        if let Some(token) = self.watch.take() {
            handle.remove(token);
        }
        for shot in self.shots {
            shot.failed(ipc, why);
        }
    }

    pub(crate) fn finish<S: 'static, R: ExportMem<TextureMapping = M>>(self, handle: &LoopHandle<'static, S>, ipc: &mut crate::ipc::IpcState, renderer: Option<&mut R>)
    where
        R::TextureId: 'static,
        R::Error: std::fmt::Display,
    {
        if !self.fence.is_reached() {
            return self.failed(handle, ipc, "the GPU did not finish the screenshot");
        }
        // A replacement can have the same DRM node and different GL objects.
        let Some(renderer) = renderer.filter(|r| r.context_id().erased() == self.context) else {
            return self.failed(handle, ipc, "the display's renderer changed before the screenshot was ready");
        };
        if let Some(token) = self.watch.take() {
            handle.remove(token);
        }
        for shot in self.shots {
            crate::screenshot::finish(ipc, renderer, shot);
        }
    }
}

pub(crate) fn shot_fence(renderer: &mut GlesRenderer) -> Option<SyncPoint> {
    if !renderer.capabilities().contains(&Capability::ExportFence) {
        return None;
    }
    let display = renderer.egl_context().display().clone();
    renderer
        .with_context(|gl| {
            let fence = egl::fence::EGLFence::create(&display).ok()?;
            // SAFETY: with_context made this renderer current. Flush the
            // pixel copies and their fence before exporting it.
            unsafe { gl.Flush() };
            Some(SyncPoint::from(fence))
        })
        .ok()
        .flatten()
}

type DrmMapping = <UdevRenderer<'static> as ExportMem>::TextureMapping;

fn submit_shots(
    handle: &LoopHandle<'static, AnvilState<UdevData>>,
    readbacks: &mut Vec<(DrmNode, ShotBatch<DrmMapping>)>,
    ipc: &mut crate::ipc::IpcState,
    node: DrmNode,
    renderer: &mut UdevRenderer<'_>,
    shots: Vec<crate::screenshot::Pending<DrmMapping>>,
) {
    if shots.is_empty() {
        return;
    }
    if let Some(fence) = shot_fence(renderer.as_mut()) {
        readbacks.push((node, ShotBatch::new(handle, renderer, shots, fence)));
    } else {
        // Older EGL drivers without sync objects still need to map here.
        for shot in shots {
            crate::screenshot::finish(ipc, renderer, shot);
        }
    }
}

fn finish_shots(state: &mut AnvilState<UdevData>) {
    let UdevData { readbacks, gpus, .. } = &mut state.backend_data;
    for (node, batch) in readbacks.extract_if(.., |(_, batch)| batch.ready()) {
        let start = Instant::now();
        let mut renderer = gpus.single_renderer(&node).ok();
        batch.finish(&state.handle, &mut state.ipc, renderer.as_mut());
        state.timings.phase("screenshot readback", start);
    }
}

fn watch_fence<S: 'static>(handle: &LoopHandle<'static, S>, fence: &SyncPoint) -> std::rc::Rc<std::cell::Cell<Option<RegistrationToken>>> {
    use smithay::reexports::calloop::{Interest, Mode, PostAction, generic::Generic};

    let watch = std::rc::Rc::new(std::cell::Cell::new(None));
    if let Some(fd) = fence.export() {
        let token = watch.clone();
        let source = Generic::new(fd, Interest::READ, Mode::OneShot);
        let registered = handle.insert_source(source, move |_, _, _| {
            token.set(None);
            Ok(PostAction::Remove)
        });
        watch.set(registered.ok());
    }
    watch
}

/// A capture can be the last work on a resting display. The physical
/// displays and REMOTE-1 share this loop, even when one goes away.
#[derive(Default)]
pub(crate) struct CaptureFences {
    watches: Vec<CaptureWatch>,
}

struct CaptureWatch {
    frame: smithay::wayland::image_copy_capture::FrameRef,
    /// None once calloop reports the fence, or if it has no usable fd.
    token: std::rc::Rc<std::cell::Cell<Option<RegistrationToken>>>,
}

impl CaptureFences {
    fn needs_check(&self) -> bool {
        self.watches.iter().any(|w| w.token.get().is_none())
    }

    pub(crate) fn timeout(&self, idle: Duration) -> Duration {
        if self.needs_check() { idle.min(Duration::from_millis(8)) } else { idle }
    }

    /// Finish before the desktop tick retires ended shares and the loop
    /// flushes clients. A fence never needs a repaint.
    pub(crate) fn after_dispatch<B: Backend + 'static>(&mut self, state: &mut AnvilState<B>) {
        if !state.captures.drawn_changed && !self.needs_check() {
            return;
        }
        for (frame, sync) in state.captures.gpu_frames() {
            if self.watches.iter().any(|w| w.frame == *frame) {
                continue;
            }
            self.watches.push(CaptureWatch { frame: frame.clone(), token: watch_fence(&state.handle, sync) });
        }
        if self.needs_check() {
            state.captures.finish();
        }
        state.captures.drawn_changed = false;
        // A client can cancel its frame before the fence signals. A
        // different display's draw can also have finished it already.
        self.watches.retain(|watch| {
            if state.captures.gpu_frames().any(|(frame, _)| watch.frame == *frame) {
                return true;
            }
            if let Some(token) = watch.token.take() {
                state.handle.remove(token);
            }
            false
        });
    }
}

pub fn run_udev(running: std::sync::Arc<std::sync::atomic::AtomicBool>) -> ExitCode {
    // Where each frame's time goes inside Smithay's compositor, for the
    // timings and the record of dropped frames (frames.rs).
    let _ = smithay::backend::renderer::PHASE_HOOK.set(crate::render::add_part);
    let mut event_loop = EventLoop::try_new().unwrap();
    let display = match Display::new() {
        Ok(display) => display,
        Err(err) => {
            error!(?err, "Could not start the Wayland display");
            return ExitCode::FAILURE;
        }
    };
    let mut display_handle = display.handle();

    /*
     * Initialize session
     */
    let (session, notifier) = match LibSeatSession::new() {
        Ok(ret) => ret,
        Err(err) => {
            error!("Could not initialize a session: {}", err);
            return ExitCode::FAILURE;
        }
    };

    let session_active = session.clone();
    let drm_display_handle = display_handle.clone();
    let mut state = match start_after_seat_activation(
        &mut event_loop,
        notifier,
        move || session_active.is_active(),
        Duration::from_secs(10),
        |event_loop| {
            /*
             * Initialize the compositor
             */
            let Some(primary_gpu) = choose_primary_gpu(&test_seat().unwrap_or_else(|| session.seat())) else {
                error!("No GPU!");
                return Err(());
            };
            info!("Using {} as primary gpu.", primary_gpu);

            let gpus = GpuManager::new(GbmGlesBackend::with_factory(|display| {
                let context = EGLContext::new_with_priority(display, ContextPriority::High)?;
                let mut capabilities = unsafe { GlesRenderer::supported_capabilities(&context)? };
                if std::env::var("ANVIL_GLES_DISABLE_INSTANCING").is_ok() {
                    capabilities.retain(|capability| *capability != Capability::Instancing);
                }
                Ok(unsafe { GlesRenderer::with_capabilities(context, capabilities)? })
            }))
            .unwrap();

            let (pads_opened, pads) = smithay::reexports::calloop::channel::channel::<crate::contacts::Pad>();
            // libinput on a thread of its own (`input_thread`): its events, and
            // its asks for devices opened (the session is the loop's).
            // (Always: the switch can be turned on at any time. Two event sources
            // that cost nothing while there's nothing on them.)
            let ((events, events_in), (requests, requests_in)) =
                (smithay::reexports::calloop::channel::channel::<Vec<crate::input_thread::Item>>(), smithay::reexports::calloop::channel::channel::<crate::contacts::Request>());
            let (thread_senders, thread_receivers) = (Some((events, requests)), Some((events_in, requests_in)));
            let data = UdevData {
                dh: display_handle.clone(),
                dmabuf_state: (DmabufState::new(), None),
                dmabuf_checks: None,
                syncobj_state: None,
                session,
                primary_gpu,
                gpus,
                readbacks: Vec::new(),
                backends: HashMap::new(),
                pointer_element: PointerElement::default(),
                #[cfg(feature = "debug")]
                fps_texture: None,
                debug_flags: DebugFlags::empty(),
                keyboards: Vec::new(),
                pointers: Vec::new(),
                input_settings: None,
                white_point: [1.0; 3],
                displays_off: false,
                outputs_off: Default::default(),
                loop_handle: event_loop.handle(),
                libinput: None,
                touch_filter: None,
                touch: Default::default(),
                palm_kind: None,
                filter_restart: 0,
                pads_opened,
                pad_watches: HashMap::new(),
                input_thread: None,
                input_thread_stopping: false,
                thread_keyboards: Vec::new(),
                thread_pointers: Vec::new(),
                thread_senders,
                dormant: HashMap::new(),
                remote: None,
                seen_monitors: seen_monitors::SeenMonitors::load(crate::layout::monitors_path()),
            };
            let mut state = AnvilState::init(display, event_loop.handle(), data, true, running).map_err(|why| error!("{why}"))?;
            // (Before any display is set up: settings from before Olo fitted
            // new displays keep the displays this run sees at their scale.)
            state.keep_displays_from_before();

            // The pads libinput opens, each watched for its contacts while anyone
            // asks (`contacts`).
            if let Err(e) = event_loop.handle().insert_source(pads, |event, _, state| {
                if let smithay::reexports::calloop::channel::Event::Msg(pad) = event {
                    watch_pad(state, pad);
                }
            }) {
                warn!(%e, "touchpads' contacts can't be watched");
            }

            if let Some((events, requests)) = thread_receivers {
                let handle = event_loop.handle();
                let asked = handle.insert_source(requests, |event, _, state| match event {
                    // The thread has let go of the devices: libinput on the loop
                    // now (unless it went to a thread again meanwhile).
                    smithay::reexports::calloop::channel::Event::Msg(crate::contacts::Request::Stopped) => {
                        state.backend_data.input_thread_stopping = false;
                        if state.backend_data.input_thread.is_none() && state.backend_data.libinput.is_none() {
                            state.backend_data.start_libinput();
                        }
                    }
                    smithay::reexports::calloop::channel::Event::Msg(request) => request.answer(&mut state.backend_data.session),
                    smithay::reexports::calloop::channel::Event::Closed => {}
                });
                let read = handle.insert_source(events, |event, _, state| {
                    if let smithay::reexports::calloop::channel::Event::Msg(items) = event {
                        on_thread_input(state, items);
                    }
                });
                if asked.is_err() || read.is_err() {
                    error!("the input thread can't be heard: libinput on the loop");
                    state.backend_data.thread_senders = None;
                }
            }

            /*
             * Initialize libinput backend
             */
            state.backend_data.start_libinput();

            Ok(state)
        },
        move |event, &mut (), data| match event {
            SessionEvent::PauseSession => {
                data.buttons_gone(None);
                // (A swipe going on goes back as it began: what libinput
                // says of its end now is no lift.)
                data.swipe_interrupted();
                if let Some((libinput, _)) = data.backend_data.libinput.as_mut() {
                    libinput.suspend();
                }
                if let Some(thread) = &data.backend_data.input_thread {
                    thread.send(crate::input_thread::Command::Suspend);
                    // (Another's screens now: no cursor of ours to move.)
                    thread.view.lock().unwrap_or_else(|e| e.into_inner()).plane = None;
                }
                info!("pausing session");
                data.headphones_settings();

                for backend in data.backend_data.backends.values_mut() {
                    if backend.drm_output_manager.device().is_active() {
                        backend.drm_output_manager.pause();
                    }
                    backend.active_leases.clear();
                    if let Some(lease_global) = backend.leasing_global.as_mut() {
                        lease_global.suspend();
                    }
                }
            }
            SessionEvent::ActivateSession => {
                info!("resuming session");
                data.headphones_settings();

                if let Some((libinput, _)) = data.backend_data.libinput.as_mut()
                    && let Err(err) = libinput.resume()
                {
                    error!("Failed to resume libinput context: {:?}", err);
                }
                if let Some(thread) = &data.backend_data.input_thread {
                    thread.send(crate::input_thread::Command::Resume);
                }
                if data.backend_data.libinput.is_none() && data.backend_data.input_thread.is_none() {
                    data.backend_data.start_libinput();
                }
                // Keep the existing modes. A card may have left while the
                // session was paused, before its udev event reaches us.
                for (&node, backend) in resumed_cards(data.backend_data.backends.iter_mut(), |card| card.drm_output_manager.lock().activate(false)) {
                    if let Some(lease_global) = backend.leasing_global.as_mut() {
                        lease_global.resume::<AnvilState<UdevData>>();
                    }
                    data.handle.insert_idle(move |data| data.wake_outputs(node));
                }
                // Whoever had the screens may have changed their ramps.
                let gains = data.backend_data.white_point;
                data.backend_data.set_white_point(gains);
            }
        },
        move |state| {
            /*
             * Initialize the udev backend
             */
            let udev_backend = match UdevBackend::new(&state.seat_name) {
                Ok(ret) => ret,
                Err(err) => {
                    error!(error = ?err, "Failed to initialize udev backend");
                    return Err(());
                }
            };
            let primary_gpu = state.backend_data.primary_gpu;

            // We try to initialize the primary node before others to make sure
            // any display only node can fall back to the primary node for rendering
            let primary_node = primary_gpu.node_with_type(NodeType::Primary).and_then(|node| node.ok());
            let primary_device =
                udev_backend.device_list().find(|(device_id, _)| primary_node.map(|primary_node| *device_id == primary_node.dev_id()).unwrap_or(false) || *device_id == primary_gpu.dev_id());

            // On a GPU without modesetting (Apple silicon's asahi), a
            // display controller may provide the primary renderer through
            // Mesa's kmsro. It can come after a display-only adapter.
            let mut waiting_for_primary = HashSet::new();
            let primary_device_id = primary_device.map(|(id, _)| id);
            let others = udev_backend.device_list().filter(|&(id, _)| Some(id) != primary_device_id);
            let first = primary_device.into_iter().chain(others);
            scan_cards(&mut waiting_for_primary, first, udev_backend.device_list(), false, |id, path| {
                let node = DrmNode::from_dev_id(id).map_err(DeviceAddError::DrmNode)?;
                if Some(id) != primary_device_id && left_asleep(path) {
                    info!("{} left asleep: nothing is plugged into it", path.display());
                    state.backend_data.dormant.insert(node, path.to_owned());
                    return Ok(false);
                }
                state.device_added(node, path)
            });
            #[cfg_attr(not(feature = "egl"), allow(unused_mut))]
            let mut renderer = match state.backend_data.gpus.single_renderer(&primary_gpu) {
                Ok(renderer) => renderer,
                Err(err) => {
                    error!("Can't start the desktop without a working renderer on {primary_gpu}: {err}");
                    return Err(());
                }
            };
            state.shm_state.update_formats(renderer.shm_formats());

            #[cfg(feature = "debug")]
            {
                #[allow(deprecated)]
                let fps_image = image::io::Reader::with_format(std::io::Cursor::new(FPS_NUMBERS_PNG), image::ImageFormat::Png).decode().unwrap();
                let fps_texture =
                    renderer.import_memory(&fps_image.to_rgba8(), Fourcc::Abgr8888, (fps_image.width() as i32, fps_image.height() as i32).into(), false).expect("Unable to upload FPS texture");

                for backend in state.backend_data.backends.values_mut() {
                    for surface in backend.surfaces.values_mut() {
                        surface.fps_element = Some(FpsElement::new(fps_texture.clone()));
                    }
                }
                state.backend_data.fps_texture = Some(fps_texture);
            }

            #[cfg(feature = "egl")]
            {
                info!(?primary_gpu, "Trying to initialize EGL Hardware Acceleration",);
                match renderer.bind_wl_display(&drm_display_handle) {
                    Ok(_) => info!("EGL hardware-acceleration enabled"),
                    Err(err) => info!(?err, "Failed to initialize EGL hardware-acceleration"),
                }
            }

            // Screen captures draw into dmabufs of what the primary GPU renders.
            state.captures.dma = crate::capture::dma_constraints(primary_gpu, AsRef::<GlesRenderer>::as_ref(&renderer).egl_context().dmabuf_render_formats());

            if let Some(default_feedback) = primary_feedback(primary_gpu.dev_id(), renderer.dmabuf_formats()).and_then(build_feedback) {
                let (dmabuf_state, global) = &mut state.backend_data.dmabuf_state;
                *global = Some(dmabuf_state.create_global_with_default_feedback::<AnvilState<UdevData>>(&drm_display_handle, &default_feedback));
                let egl_display = AsRef::<GlesRenderer>::as_ref(&renderer).egl_context().display().clone();
                let (checked, answers) = smithay::reexports::calloop::channel::channel();
                let node = primary_gpu.dev_path_with_type(smithay::backend::drm::NodeType::Render).or_else(|| primary_gpu.dev_path());
                let registered = state.handle.insert_source(answers, |event, _, state: &mut AnvilState<UdevData>| {
                    use crate::dmabuf_check::Answer;
                    match event {
                        smithay::reexports::calloop::channel::Event::Msg(Answer::Checked { id, ok }) => {
                            if let Some((dmabuf, notifier, gate)) = state.backend_data.dmabuf_checks.as_mut().and_then(|c| c.finish(id)) {
                                state.dmabuf_checked(dmabuf, notifier, ok, Some(gate));
                            }
                        }
                        smithay::reexports::calloop::channel::Event::Msg(Answer::Bind) => {
                            let data = &mut state.backend_data;
                            if let Some(checks) = &data.dmabuf_checks {
                                let (gpus, primary) = (&mut data.gpus, data.primary_gpu);
                                checks.bind_renderer(|| {
                                    if let Ok(mut renderer) = gpus.single_renderer(&primary) {
                                        let _ = smithay::backend::renderer::Renderer::cleanup_texture_cache(&mut renderer);
                                        let _ = AsMut::<GlesRenderer>::as_mut(&mut renderer).with_context(|gl| unsafe { gl.Finish() });
                                    }
                                });
                            }
                        }
                        smithay::reexports::calloop::channel::Event::Closed => {}
                    }
                });
                match registered {
                    Ok(_) => state.backend_data.dmabuf_checks = Some(crate::dmabuf_check::Checks::new(egl_display, node, checked)),
                    Err(err) => warn!("Couldn't register the dma-buf check worker: {err}"),
                }
            }

            let gpus = &mut state.backend_data.gpus;
            state.backend_data.backends.values_mut().for_each(|backend_data| {
                // Update the per drm surface dmabuf feedback
                backend_data.surfaces.values_mut().for_each(|surface_data| {
                    surface_data.dmabuf_feedback = surface_data
                        .dmabuf_feedback
                        .take()
                        .or_else(|| surface_data.drm_output.with_compositor(|compositor| get_surface_dmabuf_feedback(primary_gpu, surface_data.render_node, gpus, compositor.surface())));
                });
            });

            // Expose syncobj protocol if supported by primary GPU
            if let Some(primary_node) = state.backend_data.primary_gpu.node_with_type(NodeType::Primary).and_then(|x| x.ok())
                && let Some(backend) = state.backend_data.backends.get(&primary_node)
            {
                let import_device = backend.drm_output_manager.device().device_fd().clone();
                if supports_syncobj_eventfd(&import_device) {
                    let syncobj_state = DrmSyncobjState::new::<AnvilState<UdevData>>(&drm_display_handle, import_device);
                    state.backend_data.syncobj_state = Some(syncobj_state);
                }
            }

            state
                .handle
                .insert_source(udev_backend, move |event, devices, data| {
                    let arriving = match event {
                        UdevEvent::Added { device_id, path } => Some((device_id, path)),
                        UdevEvent::Changed { device_id } => {
                            let Ok(node) = DrmNode::from_dev_id(device_id) else { return };
                            let Some(path) = data.backend_data.dormant.get(&node).cloned() else {
                                data.device_changed(node);
                                return;
                            };
                            if left_asleep(&path) {
                                return;
                            }
                            data.backend_data.dormant.remove(&node);
                            info!("{}: a display plugged in, opening it", path.display());
                            Some((device_id, path))
                        }
                        UdevEvent::Removed { device_id } => {
                            waiting_for_primary.remove(&device_id);
                            data.device_removed(device_id, &mut waiting_for_primary);
                            None
                        }
                    };
                    let incoming = arriving.as_ref().map(|(id, path)| (*id, path.as_path()));
                    let ready = !waiting_for_primary.is_empty() && data.backend_data.backends.values().any(|b| b.owns_renderer && b.render_node == Some(data.backend_data.primary_gpu));
                    scan_cards(&mut waiting_for_primary, incoming, devices.device_list(), ready, |id, path| {
                        let node = DrmNode::from_dev_id(id).map_err(DeviceAddError::DrmNode)?;
                        data.device_added(node, path)
                    });
                })
                .unwrap();

            Ok(())
        },
    ) {
        Ok(state) => state,
        Err(SeatStartError::Activation(SeatActivationError::TimedOut)) => {
            error!("the login session wasn't activated within 10 seconds; not opening DRM devices");
            return ExitCode::FAILURE;
        }
        Err(SeatStartError::Activation(SeatActivationError::Loop(err))) => {
            error!("couldn't wait for login session activation: {err}");
            return ExitCode::FAILURE;
        }
        Err(SeatStartError::Init(())) => return ExitCode::FAILURE,
    };

    /*
     * And run our loop
     */

    let mut fences = CaptureFences::default();
    let mut status = ExitCode::SUCCESS;
    while state.running.load(Ordering::SeqCst) {
        // A capture shortens the usual timeout only while the GPU has
        // work outstanding without a pollable fence.
        let timeout = state.backend_data.readbacks.iter().fold(fences.timeout(state.loop_timeout()), |idle, (_, batch)| batch.timeout(idle));
        let result = event_loop.dispatch(Some(timeout), &mut state);
        if let Err(err) = result {
            if state.running.swap(false, Ordering::SeqCst) {
                error!(%err, "the desktop event loop failed");
                status = ExitCode::FAILURE;
            }
        } else {
            let start = Instant::now();
            state.space.refresh();
            state.popups.cleanup();
            state.timings.phase("space refresh", start);
            finish_shots(&mut state);
            let t = Instant::now();
            fences.after_dispatch(&mut state);
            state.tick();
            state.timings.phase("tick", t);
            state.timings.handled(|| "tick".into(), start);
            let start = Instant::now();
            display_handle.flush_clients().unwrap();
            state.timings.handled(|| "flushing to clients".into(), start);
            state.timings.phase("flushing to clients", start);
        }
    }
    state.save_layout();
    state.save_handover();
    // The dmabuf worker ends while EGL is still up.
    if let Some(checks) = state.backend_data.dmabuf_checks.as_mut() {
        checks.stop();
    }
    // A colour matrix outlives us: leave the screens as they were.
    for backend in state.backend_data.backends.values() {
        let crtcs: Vec<crtc::Handle> = backend.ctm.borrow().keys().copied().collect();
        for crtc in crtcs {
            set_ctm(backend, crtc, [1.0; 3], AtomicCommitFlags::empty());
        }
    }
    // Leave the displays showing what they show: the next app_server (an
    // upgrade, a restart) or the greeter takes them from there. Smithay
    // would otherwise put back the state from before we started, which
    // flickers and, with DRM master already handed back, only fails
    // ("Failed to restore previous state … Permission denied").
    for backend in state.backend_data.backends.values_mut() {
        backend.drm_output_manager.pause();
    }
    status
}

impl DrmLeaseHandler for AnvilState<UdevData> {
    fn drm_lease_state(&mut self, node: DrmNode) -> &mut DrmLeaseState {
        self.backend_data.backends.get_mut(&node).unwrap().leasing_global.as_mut().unwrap()
    }

    fn lease_request(&mut self, node: DrmNode, request: DrmLeaseRequest) -> Result<DrmLeaseBuilder, LeaseRejected> {
        let backend = self.backend_data.backends.get(&node).ok_or(LeaseRejected::default())?;

        let drm_device = backend.drm_output_manager.device();
        let mut builder = DrmLeaseBuilder::new(drm_device);
        for conn in request.connectors {
            if let Some((_, crtc)) = backend.non_desktop_connectors.iter().find(|(handle, _)| *handle == conn) {
                builder.add_connector(conn);
                builder.add_crtc(*crtc);
                let planes = drm_device.planes(crtc).map_err(LeaseRejected::with_cause)?;
                let (primary_plane, primary_plane_claim) =
                    planes.primary.iter().find_map(|plane| drm_device.claim_plane(plane.handle, *crtc).map(|claim| (plane, claim))).ok_or_else(LeaseRejected::default)?;
                builder.add_plane(primary_plane.handle, primary_plane_claim);
                if let Some((cursor, claim)) = planes.cursor.iter().find_map(|plane| drm_device.claim_plane(plane.handle, *crtc).map(|claim| (plane, claim))) {
                    builder.add_plane(cursor.handle, claim);
                }
            } else {
                tracing::warn!(?conn, "Lease requested for desktop connector, denying request");
                return Err(LeaseRejected::default());
            }
        }

        Ok(builder)
    }

    fn new_active_lease(&mut self, node: DrmNode, lease: DrmLease) {
        let backend = self.backend_data.backends.get_mut(&node).unwrap();
        backend.active_leases.push(lease);
    }

    fn lease_destroyed(&mut self, node: DrmNode, lease: u32) {
        let backend = self.backend_data.backends.get_mut(&node).unwrap();
        backend.active_leases.retain(|l| l.id() != lease);
    }
}

impl DrmSyncobjHandler for AnvilState<UdevData> {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.backend_data.syncobj_state.as_mut()
    }
}

/// What goes to a display with each frame, for when it is presented:
/// the windows' presentation feedback, and what the frame showed of the
/// windows programs watch (`surface_sight`).
pub type Presented = Option<(OutputPresentationFeedback, crate::surface_sight::Drawn)>;

pub type RenderSurface = GbmBufferedSurface<GbmAllocator<DrmDeviceFd>, Presented>;

pub type GbmDrmCompositor = DrmCompositor<GbmAllocator<DrmDeviceFd>, GbmDevice<DrmDeviceFd>, Presented, DrmDeviceFd>;

struct SurfaceData {
    dh: DisplayHandle,
    loop_handle: LoopHandle<'static, AnvilState<UdevData>>,
    device_id: DrmNode,
    render_node: Option<DrmNode>,
    output: Output,
    /// The connector's modes, for `Backend::set_mode`.
    drm_modes: ConnectorModes,
    drm_output: DrmOutput<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, Presented, DrmDeviceFd>,
    disable_direct_scanout: bool,
    #[cfg(feature = "debug")]
    fps: fps_ticker::Fps,
    #[cfg(feature = "debug")]
    fps_element: Option<FpsElement<MultiTexture>>,
    dmabuf_feedback: Option<SurfaceDmabufFeedback>,
    last_presentation_time: Option<Time<Monotonic>>,
    vblank_throttle_timer: Option<RegistrationToken>,
    /// Looks in a row that found nothing new (`render::IDLE_FRAMES`).
    idle_frames: u32,
    /// Resting: its next look is `render::rest_for` away, unless woken
    /// (`Backend::wake`).
    asleep: bool,
    /// The timer for its next look when no frame is on its way (resting,
    /// woken, or after a frame with nothing new); a look sooner cancels it.
    retest: Option<(RegistrationToken, Instant)>,
    /// When a frame last couldn't be put on it and its card was looked
    /// at again for that (`frame_finish`): not again for a while, however
    /// many frames fail.
    doubted: Option<Instant>,
    /// When it last looked, so a wake comes no sooner than a frame after.
    last_look: Option<Instant>,
    /// Its frames' pacing and record (frames.rs).
    pacing: crate::frames::Pacing,
    /// The display refused a frame's commit (planes it wouldn't take):
    /// from then on everything is drawn into the frame, the pointer too.
    planes_refused: bool,
    /// The mode the DRM compositor uses while measuring a mirror's source.
    mirror_mode: Option<OutputModeSource>,
    /// The colours the pointer's pixels were last said to be copied into
    /// on its cursor plane (`color::cursor_pixels`; None inside: as they
    /// are). None: not said yet.
    cursor_color: Option<Option<smithay::backend::renderer::gles::color::ColorTarget>>,
    /// Its cursor plane is the CRTC's own (not an overlay plane standing in
    /// for one): the kernel's legacy cursor move reaches it
    /// (`input_thread`).
    real_cursor_plane: bool,
    /// HDR's blending buffer while it shows HDR (`color`).
    hdr: Option<crate::color::HdrFrame>,
    /// Its connector's HDR signal still to be set (a commit refused while
    /// a flip was in flight: again at vblank).
    color_pending: bool,
    /// The HDR metadata blob its connector holds (0: none).
    hdr_blob: u64,
}

impl SurfaceData {
    fn follow_scene(&mut self, mirror_scale: Option<Scale<f64>>) {
        if let Some(mode) = mirror_mode_change(&self.output, &mut self.mirror_mode, mirror_scale) {
            self.drm_output.with_compositor(|c| c.set_output_mode_source(mode));
        }
    }
}

/// Measure surfaces, damage and opaque regions at the source scale. The
/// buffer size and rotation belong to the mirror. Go back to tracking the
/// display itself when it draws its own scene again.
fn mirror_mode_change(output: &Output, last: &mut Option<OutputModeSource>, scale: Option<Scale<f64>>) -> Option<OutputModeSource> {
    let next = scale.and_then(|scale| Some(OutputModeSource::Static { size: output.current_mode()?.size, scale, transform: output.current_transform() }));
    if *last == next {
        return None;
    }
    *last = next.clone();
    Some(next.unwrap_or_else(|| output.into()))
}

/// A page flip reached the display. Finish timing the input it showed
/// and use that display's refresh period to schedule its next frame.
fn frame_arrived(
    space: &Space<WindowElement>,
    mirrors: &[Output],
    hidden: &[Output],
    felt: &mut crate::felt::Felt<smithay::reexports::wayland_server::backend::ClientId>,
    flipped: impl Fn(&Output) -> bool,
) -> Option<(Output, Duration)> {
    // A mirror has a scanout of its own even though its windows live
    // on the source. Finish its flip before asking for the next frame.
    let output = space.outputs().chain(mirrors).chain(hidden).find(|o| flipped(o))?;
    let mode = output.current_mode()?;
    crate::state::felt_shown(felt, output);
    Some((output.clone(), Duration::from_secs_f64(1_000f64 / mode.refresh as f64)))
}

/// If the driver refuses the queued frame, no flip may be left to wake us.
/// Reset that output's buffers and target the next vblank with the usual
/// pacing delay (immediately for a copy). An inactive device waits for resume.
fn finish_vblank(error: Option<SwapBuffersError>, reset_buffers: impl FnOnce(), schedule_render: impl FnOnce()) {
    match error {
        None | Some(SwapBuffersError::AlreadySwapped) => {}
        Some(SwapBuffersError::TemporaryFailure(e)) if matches!(e.downcast_ref::<DrmError>(), Some(DrmError::DeviceInactive)) => return,
        Some(SwapBuffersError::TemporaryFailure(_)) => reset_buffers(),
        Some(err @ SwapBuffersError::ContextLost(_)) => panic!("Rendering loop lost: {err}"),
    }
    schedule_render();
}

/// Look at `crtc`'s display when `timer` fires, for `target` (now, if
/// None). The token goes in `SurfaceData::retest`.
fn schedule_look(
    handle: &smithay::reexports::calloop::LoopHandle<'static, AnvilState<UdevData>>,
    node: DrmNode,
    crtc: crtc::Handle,
    timer: Timer,
    target: Option<Time<Monotonic>>,
) -> Option<(RegistrationToken, Instant)> {
    let due = timer.current_deadline()?;
    handle
        .insert_source(timer, move |_, _, data| {
            // (Fired: nothing to cancel.)
            if let Some(s) = data.backend_data.backends.get_mut(&node).and_then(|b| b.surfaces.get_mut(&crtc)) {
                s.retest = None;
            }
            let target = target.unwrap_or_else(|| data.clock.now());
            data.render(node, Some(crtc), target);
            TimeoutAction::Drop
        })
        .ok()
        .map(|token| (token, due))
}

fn cancel_look(handle: &smithay::reexports::calloop::LoopHandle<'static, AnvilState<UdevData>>, (token, due): (RegistrationToken, Instant), now: Instant) {
    if due > now {
        handle.remove(token);
    } else {
        cancel_timer(handle, token);
    }
}

fn cancel_timer(handle: &smithay::reexports::calloop::LoopHandle<'static, AnvilState<UdevData>>, token: RegistrationToken) {
    if handle.disable(&token).is_ok() {
        // Poll may already have collected this timeout. Disarm it now and
        // release its slot after dispatch has consumed the ready events.
        handle.insert_idle(move |state| state.handle.remove(token));
    }
}

impl Drop for SurfaceData {
    fn drop(&mut self) {
        crate::desktop::OutputGlobal::withdraw(&self.output, &self.dh, &self.loop_handle);
    }
}

/// Smithay can commit a frame on any output on the card when setting up
/// a connector or restoring modifiers. Even a black frame wakes a monitor.
/// Keep only the handles. The scanner owns the current modes and CRTC map.
#[derive(Default)]
struct PendingOutputs {
    connectors: Vec<connector::Handle>,
    restore: bool,
}

enum WakeStep {
    Restore,
    Connect(connector::Handle),
    Settle,
    Draw,
}

impl PendingOutputs {
    fn setup_now(&mut self, handle: connector::Handle, asleep: bool) -> bool {
        if asleep {
            if !self.connectors.contains(&handle) {
                self.connectors.push(handle);
            }
            return false;
        }
        // A hotplug event can beat the idle callback on wake.
        self.connectors.retain(|c| *c != handle);
        true
    }

    fn restore_now(&mut self, handle: connector::Handle, asleep: bool) -> bool {
        self.connectors.retain(|c| *c != handle);
        self.restore = asleep;
        !asleep
    }

    fn wake(self, mut run: impl FnMut(WakeStep)) {
        if self.restore {
            run(WakeStep::Restore);
        }
        if !self.connectors.is_empty() {
            for handle in self.connectors {
                run(WakeStep::Connect(handle));
            }
            run(WakeStep::Settle);
        }
        run(WakeStep::Draw);
    }
}

/// The scanner may have reassigned a connector between the timer's
/// registration and its callback, even if the handle is in use again.
fn current_wait(wait: Option<&Instant>, since: Instant, connected: bool, assigned: Option<crtc::Handle>, crtc: crtc::Handle) -> bool {
    wait == Some(&since) && connected && assigned == Some(crtc)
}

/// The scanner reports no disconnect when a connector changes from
/// Connected to Unknown. Drop its wait before it can reconnect.
fn retain_connected_waits(waits: &mut HashMap<connector::Handle, Instant>, state: impl Fn(&connector::Handle) -> Option<connector::State>) {
    waits.retain(|handle, _| state(handle) == Some(connector::State::Connected));
}

/// Displays set up without an EDID, still looked at for one
/// (`look_for_edid`).
#[derive(Default)]
struct Unidentified {
    /// Each one's connector, the connector's name, and since when.
    displays: Vec<(connector::Handle, String, Instant)>,
    /// What looks at them all, while there are any.
    timer: Option<RegistrationToken>,
}

impl Unidentified {
    fn gone(&mut self, handle: connector::Handle) {
        self.displays.retain(|(h, ..)| *h != handle);
    }

    /// Those whose EDID `read` finds now, each with the output it is for:
    /// the one `shown` on its connector. One that shows nothing any more,
    /// or has been looked at for a minute, is let go.
    fn told<T>(&mut self, shown: impl Fn(&str) -> Option<Output>, mut read: impl FnMut(connector::Handle, &Output) -> Option<T>) -> Vec<(Output, T)> {
        let mut told = Vec::new();
        self.displays.retain(|(handle, name, since)| {
            let Some(output) = shown(name).filter(|_| since.elapsed() < Duration::from_secs(60)) else { return false };
            let Some(found) = read(*handle, &output) else { return true };
            told.push((output, found));
            false
        });
        told
    }
}

type MonitorFields = (Option<String>, Option<String>, Option<String>);

// Use the same names at hotplug and when the EDID comes late. A missing
// serial number doesn't replace the driver's make with the raw PNP id.
fn monitor_identity(drm: Option<MonitorFields>, sysfs: impl FnOnce() -> Option<olo_system::edid::Edid>) -> Option<(String, String, String)> {
    if let Some((Some(make), Some(model), Some(serial))) = drm {
        return Some((make, model, serial));
    }
    let edid = sysfs();
    if drm.is_none() && edid.is_none() {
        return None;
    }
    let (mut make, mut model, mut serial) = drm.unwrap_or_default();
    if let Some(edid) = edid {
        make = make.or(Some(edid.maker));
        model = model.or(edid.model);
        serial = serial.or(edid.serial);
    }
    let unknown = || "Unknown".to_owned();
    Some((make.unwrap_or_else(unknown), model.unwrap_or_else(unknown), serial.unwrap_or_else(unknown)))
}

// Smithay keeps the EGL display of the first card to register a render
// node. If that card leaves, give a sibling a chance to take over. A
// display-only adapter must reopen with the new provider's allocator.
fn take_departing_cards<N: Copy + Eq + std::hash::Hash, D>(
    cards: &mut HashMap<N, D>,
    node: N,
    primary: N,
    source: impl Fn(&D) -> (Option<N>, bool),
    mut take_over: impl FnMut(N, &mut D) -> bool,
) -> Vec<(N, D)> {
    let Some(owner) = cards.remove_entry(&node) else { return Vec::new() };
    let mut departing = Vec::new();
    if let (Some(render), true) = source(&owner.1) {
        if render == primary {
            departing.extend(cards.extract_if(|_, card| source(card).0.is_none()));
        }
        if !cards.values_mut().any(|card| source(card).0 == Some(render) && take_over(render, card)) {
            // No controller can draw on this renderer now.
            departing.extend(cards.extract_if(|_, card| source(card).0 == Some(render)));
        }
    }
    departing.push(owner);
    departing
}

// A failed setup must not unregister a sibling's working GPU.
fn release_renderer<N: Eq>(removed: Option<N>, remaining: impl Iterator<Item = Option<N>>, unregister: impl FnOnce(&N)) {
    if let Some(node) = removed
        && !remaining.flatten().any(|other| other == node)
    {
        unregister(&node);
    }
}

// Libseat tracks the original descriptor until Session::close. DRM
// shares a duplicate, so even a partial setup can return the original
// before an adapter that stayed plugged in needs to open again.
struct SeatCard {
    session: LibSeatSession,
    fd: Option<std::os::fd::OwnedFd>,
}

impl Drop for SeatCard {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take()
            && let Err(err) = self.session.close(fd)
        {
            warn!(?err, "Couldn't release the display device from the seat");
        }
    }
}

struct BackendData {
    pending_outputs: PendingOutputs,
    surfaces: HashMap<crtc::Handle, SurfaceData>,
    non_desktop_connectors: Vec<(connector::Handle, crtc::Handle)>,
    leasing_global: Option<DrmLeaseState>,
    active_leases: Vec<DrmLease>,
    drm_output_manager: DrmOutputManager<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, Presented, DrmDeviceFd>,
    drm_scanner: DrmScanner,
    render_node: Option<DrmNode>,
    /// This card supplied the GBM device registered with Smithay.
    owns_renderer: bool,
    /// It renders in software (a virtual display or vkms). Its displays aren't
    /// screens a person sees (`Backend::output_local`).
    software: bool,
    /// The highest priority the GPU's driver gives this compositor's work
    /// on it, as the driver said when the device was taken up
    /// (`olo_system::gpus::xe_highest_priority`; None: not Intel's xe).
    queue_priority: Option<u8>,
    registration_token: RegistrationToken,
    /// Night light by colour matrix, per screen.
    ctm: std::cell::RefCell<HashMap<crtc::Handle, Ctm>>,
    /// Connectors with a monitor not yet telling who it is, since when
    /// (`connector_connected` waits for its EDID).
    identifying: HashMap<connector::Handle, Instant>,
    output_setup: OutputSetup,
    unidentified: Unidentified,
    covered: CoveredTiles,
    /// The card is being looked at again by itself, a display having
    /// left it (`look_again`): which of `LOOKS_AFTER_LEAVING` is next,
    /// and its timer.
    looking_again: Option<(usize, RegistrationToken)>,
    // Release it after the outputs and the DRM manager.
    _seat_card: SeatCard,
}

/// After a display leaves a card, the card is looked at again, this long
/// after and then after each look, without being told to. A dock's
/// displays don't all leave in the one event, and the kernel doesn't
/// always say when the rest have: Ben's ThinkPad, 2026-11-10, a dock
/// unplugged with two displays on it. The scan its events asked for found
/// one gone; eleven seconds later the kernel gave up on the other ("Failed
/// to enable link training") and sent nothing, and for five minutes Olo
/// had a desktop on a display that wasn't there (and logind a computer
/// that was "docked", which wouldn't have slept with its lid shut).
/// Looking is a forced probe of the card's connectors, which says what's
/// so. Nothing runs unless a display has just left, or a frame couldn't
/// be put on one.
const LOOKS_AFTER_LEAVING: [Duration; 4] = [Duration::from_millis(1500), Duration::from_secs(4), Duration::from_secs(10), Duration::from_secs(20)];

/// How long a display is waited for to tell who it is (its EDID) before
/// it is set up by its connector alone.
const IDENTIFY_WAIT: Duration = Duration::from_secs(3);
const IDENTIFY_INTERVAL: Duration = Duration::from_millis(100);

fn next_identity_probe(elapsed: Duration) -> Option<Duration> {
    (elapsed < IDENTIFY_WAIT).then(|| IDENTIFY_INTERVAL.min(IDENTIFY_WAIT - elapsed))
}

#[derive(Debug, thiserror::Error)]
enum DeviceAddError {
    #[error("Failed to open device using libseat: {0}")]
    DeviceOpen(libseat::Error),
    #[error("Failed to duplicate the display device descriptor: {0}")]
    DeviceDuplicate(std::io::Error),
    #[error("Failed to initialize drm device: {0}")]
    DrmDevice(DrmError),
    #[error("Failed to initialize gbm device: {0}")]
    GbmDevice(std::io::Error),
    #[error("Failed to access drm node: {0}")]
    DrmNode(CreateDrmNodeError),
    #[error("Failed to add device to GpuManager: {0}")]
    AddNode(egl::Error),
    #[error("Couldn't start OpenGL ES on {0}: {1}")]
    Renderer(DrmNode, String),
    #[error("Couldn't watch the DRM device: {0}")]
    Watch(String),
    #[error("The device has no render node")]
    NoRenderNode,
    #[error("Primary GPU is missing")]
    PrimaryGpuMissing,
}

// Wayland requires a nonempty main tranche. Use the same rule for the
// global and for each output.
fn primary_feedback(device: libc::dev_t, formats: FormatSet) -> Option<DmabufFeedbackBuilder> {
    formats.iter().next()?;
    Some(DmabufFeedbackBuilder::new(device, formats))
}

fn build_feedback(builder: DmabufFeedbackBuilder) -> Option<DmabufFeedback> {
    builder.build().inspect_err(|err| warn!("Couldn't create the dma-buf format table: {err}")).ok()
}

fn get_surface_dmabuf_feedback(
    primary_gpu: DrmNode,
    render_node: Option<DrmNode>,
    gpus: &mut GpuManager<GbmGlesBackend<GlesRenderer, DrmDeviceFd>>,
    surface: &DrmSurface,
) -> Option<SurfaceDmabufFeedback> {
    let primary_formats = gpus.single_renderer(&primary_gpu).ok()?.dmabuf_formats();
    let composer = if let Some(render_node) = render_node {
        let mut renderer = gpus.single_renderer(&render_node).ok()?;
        let linear_rows = AsMut::<GlesRenderer>::as_mut(&mut renderer).linear_rows();
        Some(Composer { device: render_node.dev_id(), formats: renderer.dmabuf_formats(), linear_rows })
    } else {
        None
    };
    let planes = Planes {
        device: surface.device_fd().dev_id().inspect_err(|err| warn!("Couldn't identify the scanout device: {err}")).ok()?,
        formats: surface.plane_info().formats.iter().copied().chain(surface.planes().overlay.iter().flat_map(|p| p.formats.iter().copied())).collect(),
    };
    surface_dmabuf_feedback(primary_gpu.dev_id(), primary_formats, composer, planes)
}

/// The GPU that composes a display's frames, for what its windows are
/// offered: what it reads, and how long it wants a linear buffer's rows
/// (`GlesRenderer::linear_rows`).
struct Composer {
    device: libc::dev_t,
    formats: FormatSet,
    linear_rows: u32,
}

/// A display's planes, for what its windows are offered.
struct Planes {
    device: libc::dev_t,
    formats: FormatSet,
}

/// The buffers the windows on a display are offered to draw into, best
/// first: while they're composed, and when one could go on a plane. `None`
/// where the primary GPU takes no buffers: a list has to have its layouts.
fn surface_dmabuf_feedback(primary_gpu: libc::dev_t, primary_formats: FormatSet, composer: Option<Composer>, planes: Planes) -> Option<SurfaceDmabufFeedback> {
    let builder = primary_feedback(primary_gpu, primary_formats.clone())?;

    // A display on a GPU apps don't draw with, whose driver reads a
    // linear buffer only where its rows are a length it takes (NVIDIA's):
    // apps are offered what the primary GPU reads, and no more. It checks
    // every buffer that comes in, and the frame is copied into one that
    // GPU reads. That GPU's own layouts first (as this was) left an app
    // on the primary GPU nothing to draw into: Mesa's Vulkan driver reads
    // no further than the first tranche with its format, so making a
    // swapchain failed and the window stayed on the last frame it drew.
    // Nor can both GPUs' layouts share a tranche: it says which GPU will
    // read the buffer, and neither reads the other's.
    if let Some(composer) = &composer
        && composer.device != primary_gpu
        && composer.linear_rows > 1
    {
        let feedback = build_feedback(builder)?;
        return Some(SurfaceDmabufFeedback { render_feedback: feedback.clone(), scanout_feedback: feedback });
    }

    let (render_device, render_formats) = composer.map(|c| (c.device, c.formats)).unzip();
    // Smithay rejects a FourCC outside the global's list before it
    // tries any GPU. Other layouts of those same formats are valid.
    let render_formats = match render_formats {
        Some(formats) if render_device != Some(primary_gpu) => {
            let codes = primary_formats.iter().map(|format| format.code).collect::<std::collections::HashSet<_>>();
            formats.iter().filter(|format| codes.contains(&format.code)).copied().collect::<FormatSet>()
        }
        formats => formats.unwrap_or_default(),
    };
    let all_render_formats = primary_formats.iter().chain(render_formats.iter()).copied().collect::<FormatSet>();

    // We limit the scan-out tranche to formats we can also render from
    // so that there is always a fallback render path available in case
    // the supplied buffer can not be scanned out directly
    let planes_formats = planes.formats.intersection(&all_render_formats).copied().collect::<FormatSet>();

    let mut render = builder.clone();
    let mut scanout = builder.add_preference_tranche(planes.device, zwp_linux_dmabuf_feedback_v1::TrancheFlags::Scanout, planes_formats, 4u32..=6);
    if let Some(device) = render_device {
        render = render.add_preference_tranche(device, zwp_linux_dmabuf_feedback_v1::TrancheFlags::Sampling, render_formats.clone(), 3u32..=6);
        scanout = scanout.add_preference_tranche(device, zwp_linux_dmabuf_feedback_v1::TrancheFlags::Sampling, render_formats, 4u32..=6);
    }
    let render_feedback = build_feedback(render)?;
    let scanout_feedback = build_feedback(scanout)?;

    Some(SurfaceDmabufFeedback { render_feedback, scanout_feedback })
}

#[derive(Default)]
struct OutputSetup {
    /// Connectors waiting for a CRTC or for a mode the driver accepts.
    awaiting_retry: std::collections::HashSet<connector::Handle>,
}

enum ConnectorChange {
    Connected,
    Disconnected,
    ModesChanged,
}

#[derive(Debug, PartialEq, Eq)]
enum ConnectorAction {
    Connect(crtc::Handle),
    Disconnect(crtc::Handle),
}

impl OutputSetup {
    // A failed read says nothing about whether the monitor is still
    // connected. Keep the original deadline, then let a mode change
    // restart setup as it would after a rejected mode.
    fn probe_failed(&mut self, waits: &mut HashMap<connector::Handle, Instant>, handle: connector::Handle, elapsed: Duration) -> TimeoutAction {
        if let Some(delay) = next_identity_probe(elapsed) {
            return TimeoutAction::ToDuration(delay);
        }
        waits.remove(&handle);
        self.awaiting_retry.insert(handle);
        TimeoutAction::Drop
    }

    fn forget(&mut self, connector: connector::Handle) {
        self.awaiting_retry.remove(&connector);
    }

    fn retry_on_mode_change(&self, connector: connector::Handle, modes: &[DrmMode]) -> bool {
        !modes.is_empty() && self.awaiting_retry.contains(&connector)
    }

    fn scan_action(&mut self, change: ConnectorChange, connector: connector::Handle, crtc: Option<crtc::Handle>, modes: &[DrmMode]) -> Option<ConnectorAction> {
        match change {
            ConnectorChange::Connected if crtc.is_none() => {
                self.awaiting_retry.insert(connector);
                None
            }
            ConnectorChange::Connected => crtc.map(ConnectorAction::Connect),
            ConnectorChange::Disconnected => {
                self.forget(connector);
                crtc.map(ConnectorAction::Disconnect)
            }
            ConnectorChange::ModesChanged if self.retry_on_mode_change(connector, modes) => crtc.map(ConnectorAction::Connect),
            ConnectorChange::ModesChanged => None,
        }
    }
}

struct TileMember {
    connector: connector::Handle,
    tile: crate::tiles::Tile,
    published_mode: Option<WlMode>,
    powered_on: bool,
}

impl TileMember {
    fn whole_mode_selected(&self) -> bool {
        self.published_mode.is_some_and(|mode| (mode.size.w as u32, mode.size.h as u32) == self.tile.whole())
    }
}

fn prioritize_whole_tiles<T: Clone>(events: &mut [T], mut tile: impl FnMut(&T) -> Option<crate::tiles::Tile>) {
    let mut groups: HashMap<u32, Vec<(usize, crate::tiles::Tile)>> = HashMap::new();
    for (index, event) in events.iter().enumerate() {
        if let Some(tile) = tile(event) {
            groups.entry(tile.group).or_default().push((index, tile));
        }
    }
    for mut group in groups.into_values().filter(|group| group.len() > 1) {
        let slots: Vec<_> = group.iter().map(|(index, _)| *index).collect();
        group.sort_by_key(|(_, tile)| (tile.y, tile.x));
        let ordered: Vec<_> = group.into_iter().map(|(index, _)| events[index].clone()).collect();
        for (slot, event) in slots.into_iter().zip(ordered) {
            events[slot] = event;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TileModeChange {
    Cover,
    Uncover,
}

fn tile_mode_change(tile: crate::tiles::Tile, (before, was_on): (WlMode, bool), (after, now_on): (WlMode, bool)) -> Option<TileModeChange> {
    let is_whole = |mode: WlMode| (mode.size.w as u32, mode.size.h as u32) == tile.whole();
    let was_whole = is_whole(before);
    let now_whole = is_whole(after);
    if now_on && now_whole && !(was_on && was_whole) {
        Some(TileModeChange::Cover)
    } else if was_whole && !now_whole {
        Some(TileModeChange::Uncover)
    } else {
        None
    }
}

fn covering_tile(group: &[TileMember], connector: connector::Handle) -> Option<connector::Handle> {
    let candidates: Vec<_> = group.iter().map(|member| (member.connector, member.tile, member.powered_on && member.whole_mode_selected())).collect();
    crate::tiles::whole_through(&candidates).filter(|whole| *whole != connector)
}

/// Connectors left off while another output shows the whole panel.
#[derive(Default)]
struct CoveredTiles(Vec<CoveredTile>);

struct CoveredTile {
    connector: connector::Handle,
    whole: connector::Handle,
    restore_as: Option<crate::tiles::Tile>,
}

impl CoveredTiles {
    fn cover_if_whole_is_live(&mut self, group: &[TileMember], connector: connector::Handle) -> bool {
        if let Some(whole) = covering_tile(group, connector) {
            self.cover(connector, whole);
            return true;
        }
        // A power-off request leaves the existing whole-panel layout in place.
        self.0
            .iter()
            .find(|tile| tile.connector == connector && tile.restore_as.is_none())
            .is_some_and(|tile| group.iter().any(|member| member.connector == tile.whole && member.whole_mode_selected()))
    }

    fn cover(&mut self, connector: connector::Handle, whole: connector::Handle) {
        self.forget(connector);
        self.0.push(CoveredTile { connector, whole, restore_as: None });
    }

    fn forget(&mut self, connector: connector::Handle) {
        self.0.retain(|covered| covered.connector != connector);
    }

    fn restore_mode(&self, connector: connector::Handle) -> Option<crate::tiles::Tile> {
        self.0.iter().find(|tile| tile.connector == connector).and_then(|tile| tile.restore_as)
    }

    fn uncover(&mut self, whole: connector::Handle, as_tile: Option<crate::tiles::Tile>) -> Vec<connector::Handle> {
        let mut back = Vec::new();
        self.0.retain_mut(|tile| {
            if tile.whole != whole {
                return true;
            }
            back.push(tile.connector);
            tile.restore_as = as_tile;
            as_tile.is_some()
        });
        back
    }

    fn uncover_as_tiles(&mut self, whole: connector::Handle, tile: crate::tiles::Tile, group: &[TileMember], setup: &mut OutputSetup) -> Vec<connector::Handle> {
        let back = self.uncover(whole, Some(tile));
        // A sibling that failed before the whole output appeared has no
        // cover record. Keep its next retry in the chosen tile layout.
        for member in group {
            if member.connector != whole && member.published_mode.is_none() && !self.0.iter().any(|covered| covered.connector == member.connector) {
                self.0.push(CoveredTile { connector: member.connector, whole, restore_as: Some(member.tile) });
                setup.awaiting_retry.insert(member.connector);
            }
        }
        back
    }
}

#[derive(Default)]
struct TileHandoff {
    whole: Option<crate::tiles::Tile>,
    tile_only: Option<crate::tiles::Tile>,
    siblings: Vec<(connector::Info, crtc::Handle)>,
}

fn tile_group(device: &BackendData, tile: crate::tiles::Tile, outputs_off: &std::collections::HashSet<String>) -> Vec<TileMember> {
    let drm = device.drm_output_manager.device();
    device
        .drm_scanner
        .connectors()
        .values()
        .filter(|info| info.state() == connector::State::Connected)
        .filter_map(|info| {
            let member = crate::tiles::of(drm, info.handle())?;
            (member.group == tile.group).then(|| {
                let surface = device.drm_scanner.crtc_for_connector(&info.handle()).and_then(|crtc| device.surfaces.get(&crtc));
                TileMember {
                    connector: info.handle(),
                    tile: member,
                    published_mode: surface.and_then(|surface| surface.output.current_mode()),
                    powered_on: surface.is_some_and(|surface| !outputs_off.contains(&surface.output.name())),
                }
            })
        })
        .collect()
}

fn active_tile_siblings(device: &BackendData, group: &[TileMember], whole: connector::Handle) -> Vec<(connector::Info, crtc::Handle)> {
    group
        .iter()
        .filter(|member| member.connector != whole && member.published_mode.is_some())
        .filter_map(|member| Some((device.drm_scanner.connectors().get(&member.connector)?.clone(), device.drm_scanner.crtc_for_connector(&member.connector)?)))
        .collect()
}

fn set_up_with_tiles<S>(state: &mut S, whole: Option<crate::tiles::Tile>, set_up: impl FnOnce(&mut S) -> Option<DrmMode>, cover_siblings: impl FnOnce(&mut S)) {
    if let Some(mode) = set_up(state)
        && let Some(tile) = whole
        && (u32::from(mode.size().0), u32::from(mode.size().1)) == tile.whole()
    {
        cover_siblings(state);
    }
}

fn mode_fits_tile(mode: DrmMode, tile: crate::tiles::Tile) -> bool {
    let (width, height) = mode.size();
    (u32::from(width), u32::from(height)) == (tile.width, tile.height)
}

fn preferred_mode(mut modes: impl Iterator<Item = DrmMode> + Clone) -> Option<DrmMode> {
    modes.clone().find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED)).or_else(|| modes.next())
}

/// The driver can replace its fallback modes after we've published the
/// output. Keep the timings used for a switch and the choices shown in
/// Preferences in step, without changing what the display is showing.
struct ConnectorModes {
    handle: connector::Handle,
    timings: Vec<DrmMode>,
}

impl ConnectorModes {
    fn find(&self, mode: WlMode) -> Option<DrmMode> {
        self.timings.iter().copied().find(|m| WlMode::from(*m) == mode)
    }

    fn refresh(&mut self, output: &Output, handle: connector::Handle, modes: &[DrmMode]) -> bool {
        if handle != self.handle || self.timings == modes {
            return false;
        }
        self.timings.clear();
        self.timings.extend_from_slice(modes);
        let current = output.current_mode();
        for old in output.modes() {
            // Smithay clears the current mode when it is deleted.
            if Some(old) != current && self.find(old).is_none() {
                output.delete_mode(old);
            }
        }
        for &mode in modes {
            output.add_mode(mode.into());
        }
        if let Some(preferred) = preferred_mode(modes.iter().copied()) {
            output.set_preferred(preferred.into());
        }
        true
    }

    fn committed(&self, output: &Output, mode: WlMode) {
        let previous = output.current_mode();
        output.change_current_state(Some(mode), None, None, None);
        // Retire a withdrawn mode only once the driver accepts a switch.
        if let Some(old) = previous
            && old != mode
            && self.find(old).is_none()
        {
            output.delete_mode(old);
        }
    }
}

/// Select the saved mode if the monitor still offers it, and keep its
/// preferred mode for the initial scale.
fn prepare_output(
    setup: &mut OutputSetup,
    connector: connector::Handle,
    name: String,
    mut physical: PhysicalProperties,
    modes: &[DrmMode],
    config: Option<&olo_protocol::OutputConfig>,
    tile_only: Option<crate::tiles::Tile>,
) -> Option<(Output, DrmMode, WlMode)> {
    setup.awaiting_retry.insert(connector);
    let allowed = || modes.iter().copied().filter(|mode| tile_only.is_none_or(|tile| mode_fits_tile(*mode, tile)));
    let preferred = preferred_mode(allowed())?;
    let native = WlMode::from(preferred);
    let selected = config.and_then(|c| c.mode.as_ref()).and_then(|m| crate::desktop::saved_resolution(m, allowed())).unwrap_or(preferred);
    let mode = WlMode::from(selected);
    // Tell clients the configured subpixel order, while keeping what
    // the monitor reported for Preferences.
    let told = physical.subpixel;
    let panel = crate::desktop::panel(&name, &physical.make, &physical.model, physical.size.into(), Some(mode.size.w), mode.refresh, told, 1.0, 0, config);
    physical.subpixel = crate::desktop::from_panel_subpixel(panel.subpixel);
    let output = Output::new(name, physical);
    output.user_data().insert_if_missing(|| crate::desktop::DrmSubpixel(told));
    for &m in modes {
        output.add_mode(WlMode::from(m));
    }
    output.set_preferred(native);
    output.change_current_state(Some(mode), None, None, None);
    Some((output, selected, native))
}

// The driver may reject a fallback mode before the EDID arrives. Only
// an accepted mode gets to set the scale for a new monitor.
fn initialize_at_scale<T, E>(
    output: &Output,
    settings: &mut olo_protocol::Settings,
    rescue: Option<&mut crate::rescue::Rescue>,
    keep: bool,
    key: &str,
    fitted: Option<f64>,
    initialize: impl FnOnce() -> Result<T, E>,
) -> Result<(T, bool), E> {
    let initialized = initialize()?;
    let changed = crate::desktop::settle_scale(settings, rescue, keep, key, &output.name(), fitted);
    let scale = settings.display.scale_for(key, &output.name());
    output.change_current_state(None, None, Some(smithay::output::Scale::Fractional(scale)), None);
    Ok((initialized, changed))
}

/// The window layout and Wayland clients can both start using the
/// output as soon as we publish it. Wait for the driver to accept it.
fn initialize_and_publish<B: Backend + 'static, T, E>(
    setup: &mut OutputSetup,
    connector: connector::Handle,
    dh: &DisplayHandle,
    space: &mut Space<WindowElement>,
    output: &Output,
    initialize: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let initialized = initialize()?;
    let global = output.create_global::<AnvilState<B>>(dh);
    output.user_data().insert_if_missing(|| crate::desktop::OutputGlobal(std::cell::RefCell::new(Some(global))));
    space.map_output(output, output.current_location());
    setup.forget(connector);
    Ok(initialized)
}

// Opening one controller can make the primary GPU available to
// adapters we saw earlier. Give those still on this seat one more try.
fn scan_cards<'a>(
    waiting: &mut HashSet<libc::dev_t>,
    incoming: impl IntoIterator<Item = (libc::dev_t, &'a Path)>,
    devices: impl IntoIterator<Item = (libc::dev_t, &'a Path)>,
    mut ready: bool,
    mut open: impl FnMut(libc::dev_t, &Path) -> Result<bool, DeviceAddError>,
) {
    let mut try_card = |id, path: &Path, waiting: &mut HashSet<_>| match open(id, path) {
        Ok(provides_primary) => provides_primary,
        Err(DeviceAddError::PrimaryGpuMissing) => {
            waiting.insert(id);
            false
        }
        Err(err) => {
            error!("Skipping device {id}: {err}");
            false
        }
    };
    for (id, path) in incoming {
        ready |= try_card(id, path, waiting);
    }
    if ready && !waiting.is_empty() {
        let pending = std::mem::take(waiting);
        for (id, path) in devices {
            if pending.contains(&id) {
                try_card(id, path, waiting);
            }
        }
    }
}

impl AnvilState<UdevData> {
    /// Whether the card provides the primary render node.
    fn device_added(&mut self, node: DrmNode, path: &Path) -> Result<bool, DeviceAddError> {
        // Try to open the device
        let fd = self.backend_data.session.open(path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK).map_err(DeviceAddError::DeviceOpen)?;

        let drm_fd = fd.try_clone();
        let seat_card = SeatCard { session: self.backend_data.session.clone(), fd: Some(fd) };
        let fd = DrmDeviceFd::new(DeviceFd::from(drm_fd.map_err(DeviceAddError::DeviceDuplicate)?));

        // What Intel's driver gives this compositor's work on the GPU, in
        // the driver's own words, asked here on the thread that makes its
        // contexts as the device is taken up (two system calls, once a
        // device; nothing opened): the high priority only where this
        // process may set priorities (`olo_system::caps`, the login's
        // grant). EGL says High either way (HACKING, "The GPU has
        // priorities too"), so this is what Doctor and the log go by.
        let queue_priority = olo_system::gpus::xe_highest_priority(std::os::fd::AsFd::as_fd(&fd));
        // (And the GPUs' names looked up away from this loop, for the first
        // `Request::Gpus`: a megabyte and a half of the PCI database for
        // each new device, kept after: `olo_system::gpus::pci_name`.)
        let _ = std::thread::Builder::new().name("gpu-names".into()).spawn(|| drop(olo_system::gpus::list()));
        if let Some(highest) = queue_priority {
            let first = highest >= olo_system::gpus::XE_HIGH;
            info!(device = ?node, highest, "Intel's driver: the highest GPU priority this compositor's work may have (0 low, 1 normal, 2 high){}", if first { ": the desktop comes first on this GPU" } else { "" });
        }

        // `display.keep_modes` (or `OLO_KEEP_MODES=1`): the displays' modes kept as the last
        // app_server left them, no modeset at a restart (Olo's Smithay,
        // `keep_current_modes`); else every connector switched off and
        // each display modeset from dark, as ever.
        let keep = self.settings.display.keep_modes || std::env::var_os("OLO_KEEP_MODES").is_some_and(|v| v == "1");
        smithay::backend::drm::keep_current_modes(keep);
        let (drm, notifier) = DrmDevice::new(fd.clone(), !keep).map_err(DeviceAddError::DrmDevice)?;
        let gbm = GbmDevice::new(fd).map_err(DeviceAddError::GbmDevice)?;

        let watch = || {
            self.handle
                .insert_source(notifier, move |event, metadata, data: &mut AnvilState<_>| match event {
                    DrmEvent::VBlank(crtc) => {
                        profiling::scope!("vblank", &format!("{crtc:?}"));
                        if let Some(backend) = data.backend_data.backends.get_mut(&node)
                            && backend.drm_output_manager.device().is_active()
                        {
                            retry_ctm(backend, crtc);
                            if backend.surfaces.get(&crtc).is_some_and(|s| s.color_pending)
                                && let Err(e) = set_connector_color(backend, crtc)
                            {
                                warn!(%e, "HDR signal");
                            }
                        }
                        data.frame_finish(node, crtc, metadata);
                    }
                    DrmEvent::Error(error) => {
                        error!("{:?}", error);
                    }
                })
                .map_err(|err| DeviceAddError::Watch(err.to_string()))
        };

        let mut software = false;
        let mut try_initialize_gpu = || {
            let display = unsafe { EGLDisplay::new(gbm.clone()).map_err(DeviceAddError::AddNode)? };
            let egl_device = EGLDevice::device_for_display(&display).map_err(DeviceAddError::AddNode)?;
            software = egl_device.is_software();

            let render_node = if software && test_seat().is_none() {
                let primary = self.backend_data.primary_gpu;
                // KMS can have a display without a render node. Virtio
                // can also expose a render node without 3D support.
                // Register Mesa under the node the compositor selected.
                // A display-only adapter beside a GPU still uses that GPU.
                let no_render = node == primary && node.dev_path_with_type(NodeType::Render).is_none();
                let virtual_display = primary.ty() == NodeType::Render
                    && node.node_with_type(NodeType::Render).and_then(|n| n.ok()) == Some(primary)
                    && drm.get_driver().is_ok_and(|driver| driver.name() == "virtio_gpu")
                    && all_gpus(&self.seat_name).is_ok_and(|cards| cards.len() == 1 && cards[0] == path);
                if node.ty() != NodeType::Primary || !(no_render || virtual_display) {
                    return Err(DeviceAddError::NoRenderNode);
                }
                info!(%node, %primary, "Using software EGL for the primary display");
                primary
            } else {
                egl_device.try_get_render_node().ok().flatten().unwrap_or(node)
            };
            self.backend_data.gpus.as_mut().add_node(render_node, gbm.clone()).map_err(DeviceAddError::AddNode)?;

            std::result::Result::<DrmNode, DeviceAddError>::Ok(render_node)
        };

        let render_node = try_initialize_gpu()
            .inspect_err(|err| {
                warn!(?err, "failed to initialize gpu");
            })
            .ok();

        let render = render_node.unwrap_or(self.backend_data.primary_gpu);
        let owner = self.backend_data.backends.values().find(|b| b.owns_renderer && b.render_node == Some(render));
        let owns_renderer = render_node.is_some() && owner.is_none();
        let allocator = if render_node.is_some() {
            GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT)
        } else {
            owner.ok_or(DeviceAddError::PrimaryGpuMissing)?.drm_output_manager.allocator().clone()
        };

        // Smithay creates the GLES renderer on first use. It can reject a
        // registered EGL display if the driver lacks a required extension.
        let ready = self.backend_data.gpus.single_renderer(&render).map_err(|err| DeviceAddError::Renderer(render, err.to_string())).and_then(|mut renderer| {
            let formats = renderer.as_mut().egl_context().dmabuf_render_formats().iter().filter(|format| render_node.is_some() || format.modifier == Modifier::Linear).copied().collect::<FormatSet>();
            Ok((formats, watch()?))
        });
        let (render_formats, registration_token) = ready.inspect_err(|err| {
            let UdevData { gpus, backends, .. } = &mut self.backend_data;
            release_renderer(render_node, backends.values().map(|device| device.render_node), |render| {
                gpus.as_mut().remove_node(render);
                // If the watch failed, also drop the renderer holding the device open.
                if matches!(err, DeviceAddError::Watch(_)) {
                    let _ = gpus.devices();
                }
            });
        })?;

        let framebuffer_exporter = GbmFramebufferExporter::new(gbm.clone(), render_node.into());

        // A GPU that isn't the one apps draw with (a hybrid laptop's
        // NVIDIA, wired to the HDMI port) composes its own displays, at
        // 8-bit: 10-bit had no layout two GPUs share when one composed for
        // the other, and on a second GPU's own displays it hasn't been
        // tried. (A device that can't render, a USB display adapter, has
        // the primary GPU compose for it, in the primary's formats.)
        let second = render_node.is_some_and(|n| n != self.backend_data.primary_gpu);
        if second {
            info!(device = ?node, "a second GPU: it composes its own displays (8-bit frames); windows drawn by the primary are copied to it");
        } else if render_node.is_none() {
            info!(device = ?node, "can't render: the primary GPU composes its displays");
        }
        let color_formats = if std::env::var("ANVIL_DISABLE_10BIT").is_ok() || second { SUPPORTED_FORMATS_8BIT_ONLY } else { SUPPORTED_FORMATS };
        let drm_output_manager = DrmOutputManager::new(drm, allocator, framebuffer_exporter, Some(gbm), color_formats.iter().copied(), render_formats);

        self.backend_data.backends.insert(
            node,
            BackendData {
                registration_token,
                drm_output_manager,
                drm_scanner: DrmScanner::new(),
                pending_outputs: PendingOutputs::default(),
                non_desktop_connectors: Vec::new(),
                covered: CoveredTiles::default(),
                looking_again: None,
                render_node,
                owns_renderer,
                software,
                queue_priority,
                surfaces: HashMap::new(),
                leasing_global: DrmLeaseState::new::<AnvilState<UdevData>>(&self.display_handle, &node)
                    .inspect_err(|err| {
                        warn!(?err, "Failed to initialize drm lease global for: {}", node);
                    })
                    .ok(),
                active_leases: Vec::new(),
                ctm: Default::default(),
                identifying: HashMap::new(),
                output_setup: Default::default(),
                unidentified: Unidentified::default(),
                _seat_card: seat_card,
            },
        );

        self.device_changed(node);

        Ok(render_node == Some(self.backend_data.primary_gpu))
    }

    /// Displays set up without knowing who they are: any whose EDID has
    /// come is now known by it (`display_identified`). Whether any are
    /// still to be looked at (for a minute at most).
    fn look_for_edid(&mut self, node: DrmNode) -> bool {
        let Some(device) = self.backend_data.backends.get_mut(&node) else { return false };
        let drm = device.drm_output_manager.device();
        let shown = |name: &str| device.surfaces.values().map(|s| &s.output).find(|o| o.name() == name).cloned();
        let told = device.unidentified.told(shown, |handle, output| {
            let info = display_info::for_connector(drm, handle).map(|i| (i.make(), i.model(), i.serial()));
            let who = monitor_identity(info, || output.user_data().get::<crate::power::DrmConnector>()?.edid())?;
            // (The modes listed now. Those it was set up with may be the
            // kernel's own, for a monitor without an EDID.)
            Some((who, handle, drm.get_connector(handle, false).ok().map(|c| c.modes().to_vec())))
        });
        let more = !device.unidentified.displays.is_empty();
        if !more {
            device.unidentified.timer = None;
        }
        for (output, (who, handle, modes)) in told {
            let refreshed = modes.as_deref().is_some_and(|modes| {
                self.backend_data
                    .backends
                    .get_mut(&node)
                    .and_then(|device| device.surfaces.values_mut().find(|s| s.output == output))
                    .is_some_and(|surface| surface.drm_modes.refresh(&output, handle, modes))
            });
            self.backend_data.seen_monitors.saw(&output.name(), &who, modes.as_deref().unwrap_or_default());
            // A newly confirmed identity already announces the display.
            let only_modes = refreshed && !crate::desktop::guessed(&output) && crate::desktop::display_identity(&output) == who;
            let (make, model, serial) = who;
            self.display_identified(&output, make, model, serial);
            if only_modes {
                self.ipc.broadcast(olo_protocol::Event::OutputsChanged { outputs: self.output_infos() });
            }
        }
        more
    }

    /// A display still to tell who it is (`IDENTIFY_WAIT`): looked at
    /// again, if it is still plugged in.
    fn identify_again(&mut self, node: DrmNode, handle: connector::Handle, crtc: crtc::Handle, since: Instant) -> TimeoutAction {
        let Some(device) = self.backend_data.backends.get_mut(&node) else { return TimeoutAction::Drop };
        let scanner = &device.drm_scanner;
        let connected = scanner.connectors().get(&handle).is_some_and(|info| info.state() == connector::State::Connected);
        if !current_wait(device.identifying.get(&handle), since, connected, scanner.crtc_for_connector(&handle), crtc) {
            return TimeoutAction::Drop;
        }
        match device.drm_output_manager.device().get_connector(handle, false) {
            Ok(info) if info.state() == connector::State::Connected => {
                self.connector_connected(node, info, crtc);
                // The display was set up only now, after the wait, so the
                // displays are settled as a scan settles them: the display
                // takes its saved place, the main display is followed, and
                // the windows that left it when it was unplugged come back
                // to it. On a wake from display sleep nothing else did
                // this. The wake settled the displays before this one was
                // set up, so the monitor stayed beside the others and its
                // windows stayed on the built-in panel.
                if self.backend_data.backends.get(&node).is_some_and(|d| !d.identifying.contains_key(&handle) && d.surfaces.contains_key(&crtc)) {
                    self.displays_settled();
                }
            }
            Err(_) => return device.output_setup.probe_failed(&mut device.identifying, handle, since.elapsed()),
            Ok(_) => {
                device.identifying.remove(&handle);
            }
        }
        TimeoutAction::Drop
    }

    fn connector_connected(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle) {
        let covered = self.tiles_to_cover(node, &connector);
        let handle = connector.handle();
        if let Some(device) = self.backend_data.backends.get_mut(&node) {
            device.output_setup.forget(handle);
        }
        let Some(handoff) = covered else { return };
        set_up_with_tiles(self, handoff.whole, |state| state.set_up_connector(node, connector, crtc, handoff.tile_only), |state| state.cover_tiles(node, handle, handoff.siblings));
    }

    fn set_up_connector(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle, tile_only: Option<crate::tiles::Tile>) -> Option<DrmMode> {
        let device = self.backend_data.backends.get_mut(&node)?;
        let handle = connector.handle();
        let port = crate::power::DrmConnector { card: libc::minor(node.dev_id()), name: format!("{}-{}", connector.interface().as_str(), connector.interface_id()) };
        let drm_device = device.drm_output_manager.device();

        let non_desktop = drm_device
            .get_properties(connector.handle())
            .ok()
            .and_then(|props| {
                let (info, value) = props
                    .into_iter()
                    .filter_map(|(handle, value)| {
                        let info = drm_device.get_property(handle).ok()?;

                        Some((info, value))
                    })
                    .find(|(info, _)| info.name().to_str() == Ok("non-desktop"))?;

                info.value_type().convert_value(value).as_boolean()
            })
            .unwrap_or(false);

        if !device.pending_outputs.setup_now(handle, !drm_device.is_active() || (!non_desktop && self.backend_data.displays_off)) {
            return None;
        }
        let output_name = if non_desktop { port.name.clone() } else { self.backend_data.seen_monitors.output_name(&port.name, port.card) };
        info!(?crtc, "Trying to setup connector {}", output_name,);
        let display_info = display_info::for_connector(drm_device, connector.handle());
        // The kernel's copy of the EDID when the DRM route gives nothing
        // (Apple Silicon's DCP).
        let sysfs = port.edid_bytes();
        let edid = sysfs.as_deref().and_then(olo_system::edid::parse);
        // Its colours and light, and whether it takes HDR (`color`).
        let display_color = edid_blob(drm_device, connector.handle()).or(sysfs).map(|b| olo_system::edid::color(&b)).unwrap_or_default();
        let takes_hdr = connector_takes_hdr(drm_device, connector.handle());
        // A test seat's display (vkms) may pretend to be wide or HDR, as a
        // headless screen does (`OLO_HEADLESS_COLOR`): its connector takes
        // no HDR signal, but it's drawn as one would be.
        let (display_color, takes_hdr) = match test_seat().and(crate::color::simulated()) {
            Some((display, hdr)) => (display, hdr),
            None => (display_color, takes_hdr),
        };

        // A monitor not telling yet who it is (Apple's DCP has its EDID a
        // second after a new app_server takes the displays over, as on an
        // upgrade): waited for, rather than set up by its connector, whose
        // saved place, scale, workspaces and tiles are another display's
        // or none. Windows coming back wait for it meanwhile. (A built-in
        // panel may have none to give.)
        let internal = matches!(connector.interface(), connector::Interface::EmbeddedDisplayPort | connector::Interface::LVDS | connector::Interface::DSI);
        // The monitor last seen on this connector, when it gives no EDID
        // after the wait but its connector lists that monitor's modes
        // (`seen_monitors`).
        let mut recalled = None;
        let identity = monitor_identity(display_info.map(|i| (i.make(), i.model(), i.serial())), || edid);
        let told = identity.is_some();
        if !told && !internal {
            let since = *device.identifying.entry(connector.handle()).or_insert_with(Instant::now);
            if let Some(delay) = next_identity_probe(since.elapsed()) {
                let handle = connector.handle();
                match self.handle.insert_source(Timer::from_duration(delay), move |_, _, data| data.identify_again(node, handle, crtc, since)) {
                    Ok(_) => return None,
                    Err(err) => warn!(connector = output_name, "Couldn't schedule another EDID check: {err}"),
                }
            }
            // Leases use bare connector names, which can also belong to
            // desktop monitors on other cards.
            if !non_desktop {
                recalled = self.backend_data.seen_monitors.recall_if_free(&output_name, connector.modes(), self);
                match &recalled {
                    Some((make, model, serial)) => {
                        info!(connector = output_name, make, model, serial, "no EDID after {IDENTIFY_WAIT:?}: set up as the monitor last on this connector, whose modes it lists")
                    }
                    None => warn!(connector = output_name, "no EDID after {IDENTIFY_WAIT:?}: set up by its connector, looking for it still"),
                }
            }
        } else if device.identifying.contains_key(&connector.handle()) {
            info!(connector = output_name, "the display told who it is");
        }
        let device = self.backend_data.backends.get_mut(&node)?;
        let drm_device = device.drm_output_manager.device();
        device.identifying.remove(&connector.handle());

        // (No EDID: the monitor last seen on the connector, if it lists that
        // monitor's modes.)
        let (make, model, serial_number) = recalled.clone().or(identity).unwrap_or_else(|| ("Unknown".into(), "Unknown".into(), "Unknown".into()));

        if non_desktop {
            info!("Connector {} is non-desktop, setting up for leasing", output_name);
            device.non_desktop_connectors.push((connector.handle(), crtc));
            if let Some(lease_state) = device.leasing_global.as_mut() {
                lease_state.add_connector::<AnvilState<UdevData>>(connector.handle(), output_name, format!("{make} {model}"));
            }
            None
        } else {
            let key = olo_protocol::display_key(&output_name, &make, &model, &serial_number);
            // (Remembered for when it comes back without its EDID.)
            if told && !internal {
                self.backend_data.seen_monitors.saw(&output_name, &(make.clone(), model.clone(), serial_number.clone()), connector.modes());
            }
            let config = self.settings.display.config(&key, &output_name);
            let (phys_w, phys_h) = connector.size().unwrap_or((0, 0));
            let physical = PhysicalProperties { size: (phys_w as i32, phys_h as i32).into(), subpixel: connector.subpixel().into(), make, model, serial_number };
            let Some((output, drm_mode, native)) = prepare_output(&mut device.output_setup, handle, output_name, physical, connector.modes(), config.as_ref(), tile_only) else {
                warn!(?crtc, connector = ?connector.handle(), "No modes available for the connected display");
                return None;
            };
            let hdr_capable = crate::color::hdr_capable(&display_color, internal, takes_hdr);
            info!(output = output.name(), gamut = ?display_color.gamut(), peak = ?display_color.peak_nits, hdr_capable, "colors");
            let hdr_needs_boot = internal && takes_hdr && !hdr_capable && crate::color::panel_hdr(&display_color) && !display_color.pq;
            crate::color::init_waiting(&output, display_color, hdr_capable, hdr_needs_boot);
            // Right of the others until the saved arrangement is applied.
            let x = self.space.outputs().filter_map(|o| self.space.output_geometry(o)).map(|g| g.loc.x + g.size.w).max().unwrap_or(0);
            let position = (x, 0).into();

            let fitted = olo_protocol::fitted_scale((native.size.w, native.size.h), (phys_w as i32, phys_h as i32));
            let transform = crate::desktop::rotation_transform(self.settings.display.rotation_for(&key, &output.name()));
            output.change_current_state(None, Some(transform), None, Some(position));

            output.user_data().insert_if_missing(|| UdevOutputId { crtc, device_id: node });
            output.user_data().insert_if_missing(|| port);

            #[cfg(feature = "debug")]
            let fps_element = self.backend_data.fps_texture.clone().map(FpsElement::new);

            let driver = match drm_device.get_driver() {
                Ok(driver) => driver,
                Err(err) => {
                    warn!("Failed to query drm driver: {}", err);
                    return None;
                }
            };

            let mut planes = match drm_device.planes(&crtc) {
                Ok(planes) => planes,
                Err(err) => {
                    warn!("Failed to query crtc planes: {}", err);
                    return None;
                }
            };

            // Using an overlay plane on a nvidia card breaks
            if driver.name().to_string_lossy().to_lowercase().contains("nvidia") || driver.description().to_string_lossy().to_lowercase().contains("nvidia") {
                planes.overlay = vec![];
            }

            // A display without a cursor plane draws the pointer into every
            // frame: each move is a frame of the whole screen, and when one
            // runs long the pointer waits with it. Apple's display
            // controller (apple-drm) has no cursor plane but two overlay
            // planes a CRTC that take ARGB8888, which is how macOS shows
            // its pointer: the topmost of them becomes the cursor plane,
            // and Smithay draws the pointer into a buffer of its own and
            // moves that, the frame underneath untouched. One that refuses
            // the pointer (too big, or a client's cursor it can't hold) has
            // it drawn into the frame as before.
            //
            // The first try (2026-11-01) had apple-drm refuse the page
            // flip (EINVAL) as the pointer crossed a display's edge with
            // the plane hanging off it, and app_server took a refused
            // flip as fatal, so the desktop restarted over and over.
            // Olo's Smithay now keeps the plane on the display (clipped at
            // an edge, tested when its size changes), a refused commit is
            // drawn again without planes (`planes_refused`), and
            // OLO_CURSOR_PLANE=0 leaves the overlay planes as they are.
            let real_cursor_plane = !planes.cursor.is_empty();
            if planes.cursor.is_empty() && std::env::var_os("OLO_CURSOR_PLANE").is_none_or(|v| v != "0") {
                let wanted = smithay::backend::allocator::Format { code: Fourcc::Argb8888, modifier: Modifier::Linear };
                let topmost = planes.overlay.iter().enumerate().filter(|(_, p)| p.formats.contains(&wanted)).max_by_key(|(_, p)| p.zpos.unwrap_or_default()).map(|(i, _)| i);
                if let Some(i) = topmost {
                    let mut plane = planes.overlay.remove(i);
                    info!(output = output.name(), plane = ?plane.handle, zpos = ?plane.zpos, "no cursor plane; an overlay plane holds the pointer");
                    plane.type_ = smithay::reexports::drm::control::PlaneType::Cursor;
                    planes.cursor.push(plane);
                }
            }
            // The overlay planes: a window whose buffer changes every
            // frame (a video call) could go straight to one, and the
            // frame would cost app_server nothing (what macOS does). Off
            // until the pointer and such a plane agree: a client's cursor
            // is drawn into the frame (the primary plane), which a window
            // on an overlay plane covers, and the window flips between
            // the plane and the frame as the pointer crosses it (Ben,
            // 2026-11-01: "all messed up"). OLO_OVERLAY_PLANES=1 tries
            // them; the display's "scan-out" record says what happens.
            if std::env::var_os("OLO_OVERLAY_PLANES").is_none_or(|v| v != "1") {
                planes.overlay.clear();
            }

            let render_node = device.render_node.unwrap_or(self.backend_data.primary_gpu);
            let mut renderer = self.backend_data.gpus.single_renderer(&render_node).inspect_err(|err| warn!("Couldn't initialize a renderer on {render_node}: {err}")).ok()?;
            let initialized = initialize_and_publish::<UdevData, _, _>(&mut device.output_setup, handle, &self.display_handle, &mut self.space, &output, || {
                let frames = fallback_frames(self.backend_data.displays_off, &self.backend_data.outputs_off, device.surfaces.iter().map(|(&id, surface)| (id, &surface.output)));
                initialize_at_scale(&output, &mut self.settings, self.rescue.as_mut(), self.keeps_displays, &key, fitted, || {
                    device.drm_output_manager.lock().initialize_output(crtc, drm_mode, &[handle], &output, Some(planes), &mut renderer, &frames)
                })
            });
            let (drm_output, scale_changed) = match initialized {
                Ok(drm_output) => drm_output,
                Err(err) => {
                    warn!("Failed to initialize drm output: {}", err);
                    return None;
                }
            };

            if scale_changed {
                self.handle.insert_idle(|state| state.settings_changed());
            }
            let disable_direct_scanout = std::env::var("ANVIL_DISABLE_DIRECT_SCANOUT").is_ok();

            let dmabuf_feedback = drm_output.with_compositor(|compositor| {
                compositor.set_debug_flags(self.backend_data.debug_flags);

                get_surface_dmabuf_feedback(self.backend_data.primary_gpu, device.render_node, &mut self.backend_data.gpus, compositor.surface())
            });

            let surface = SurfaceData {
                dh: self.display_handle.clone(),
                loop_handle: self.handle.clone(),
                device_id: node,
                render_node: device.render_node,
                output,
                drm_modes: ConnectorModes { handle, timings: connector.modes().to_vec() },
                drm_output,
                disable_direct_scanout,
                #[cfg(feature = "debug")]
                fps: fps_ticker::Fps::default(),
                #[cfg(feature = "debug")]
                fps_element,
                dmabuf_feedback,
                last_presentation_time: None,
                vblank_throttle_timer: None,
                idle_frames: 0,
                asleep: false,
                retest: None,
                doubted: None,
                last_look: None,
                pacing: Default::default(),
                planes_refused: false,
                mirror_mode: None,
                cursor_color: None,
                real_cursor_plane,
                hdr: None,
                color_pending: false,
                hdr_blob: 0,
            };

            let shown = surface.output.clone();
            device.surfaces.insert(crtc, surface);
            device.covered.forget(handle);
            if !told && !internal {
                if recalled.is_some() {
                    crate::desktop::guess_monitor(&shown);
                }
                device.unidentified.displays.push((handle, shown.name(), Instant::now()));
                if device.unidentified.timer.is_none() {
                    let every = Duration::from_millis(500);
                    let timer = self.handle.insert_source(Timer::from_duration(every), move |_, _, data| if data.look_for_edid(node) { TimeoutAction::ToDuration(every) } else { TimeoutAction::Drop });
                    device.unidentified.timer = timer.ok();
                }
            } else if self.monitor_confirmed(&shown, &key) {
                // (Whoever set this display up settles the displays first.)
                self.handle.insert_idle(|state| state.rehome_windows());
            }
            // (Its variable refresh rate, if the person turned it on.)
            if self.settings.display.config(&crate::desktop::display_key(&shown), &shown.name()).and_then(|c| c.vrr) == Some(true)
                && let Err(e) = self.backend_data.set_vrr(&shown, true)
            {
                warn!(output = shown.name(), %e, "variable refresh rate");
            }
            // Its colours as set, and its connector's HDR signal as they
            // say (one left on by an app_server before is cleared).
            if let Err(e) = self.apply_color(&shown) {
                warn!(output = shown.name(), %e, "colors");
            }
            if let Err(e) = self.backend_data.color_changed(&shown) {
                warn!(output = shown.name(), %e, "colors");
            }

            // kick-off rendering, then warm it if night light is on
            self.handle.insert_idle(move |state| {
                state.render(node, Some(crtc), state.clock.now());
                if let Some(backend) = state.backend_data.backends.get(&node) {
                    set_gamma(backend, crtc, state.backend_data.white_point);
                }
            });
            Some(drm_mode)
        }
    }

    /// The active tiles the connector would replace, or `None` when it
    /// is itself covered by an output showing the whole display.
    fn tiles_to_cover(&mut self, node: DrmNode, connector: &connector::Info) -> Option<TileHandoff> {
        let device = self.backend_data.backends.get_mut(&node)?;
        let drm = device.drm_output_manager.device();
        let restore_as = device.covered.restore_mode(connector.handle());
        let Some(tile) = crate::tiles::of(drm, connector.handle()) else { return Some(TileHandoff { tile_only: restore_as, ..Default::default() }) };
        let group = tile_group(device, tile, &self.backend_data.outputs_off);
        let name = format!("{}-{}", connector.interface().as_str(), connector.interface_id());
        if device.covered.cover_if_whole_is_live(&group, connector.handle()) {
            info!(connector = name, ?tile, "a tile of a display shown whole through another connector: left off");
            return None;
        }
        if restore_as.is_some() {
            return Some(TileHandoff { tile_only: Some(tile), ..Default::default() });
        }
        if !crate::tiles::offers_whole(connector, &tile) {
            info!(connector = name, ?tile, "setting up a tile as a display of its own");
            return Some(TileHandoff::default());
        }
        Some(TileHandoff { whole: Some(tile), siblings: active_tile_siblings(device, &group, connector.handle()), ..Default::default() })
    }

    fn cover_tiles(&mut self, node: DrmNode, whole: connector::Handle, up: Vec<(connector::Info, crtc::Handle)>) {
        for (info, other) in up {
            info!(connector = format!("{}-{}", info.interface().as_str(), info.interface_id()), ?whole, "a tile of a display now shown whole: left off");
            let handle = info.handle();
            self.remove_connector(node, info, other);
            if let Some(device) = self.backend_data.backends.get_mut(&node) {
                device.covered.cover(handle, whole);
            }
        }
    }

    fn restore_modifiers(&mut self, node: DrmNode) {
        let Some(device) = self.backend_data.backends.get_mut(&node) else { return };
        let render_node = device.render_node.unwrap_or(self.backend_data.primary_gpu);
        let mut renderer = self.backend_data.gpus.single_renderer(&render_node).unwrap();
        let frames = fallback_frames(self.backend_data.displays_off, &self.backend_data.outputs_off, device.surfaces.iter().map(|(&id, surface)| (id, &surface.output)));
        let _ = device.drm_output_manager.lock().try_to_restore_modifiers(&mut renderer, &frames);
    }

    fn connector_disconnected(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle) {
        let handle = connector.handle();
        if self.remove_connector(node, connector, crtc) {
            self.restore_covered_tiles(node, handle, None);
        }
    }

    fn reconcile_tile_mode(&mut self, output: &Output, previous: WlMode, was_on: bool) -> bool {
        let Some(id) = output.user_data().get::<UdevOutputId>() else { return false };
        let Some(device) = self.backend_data.backends.get(&id.device_id) else { return false };
        let Some((connector, _)) = device.drm_scanner.crtcs().find(|(_, crtc)| *crtc == id.crtc) else { return false };
        let handle = connector.handle();
        let Some(tile) = crate::tiles::of(device.drm_output_manager.device(), handle) else { return false };
        let Some(mode) = output.current_mode() else { return false };
        let now_on = self.backend_data.output_on(output);
        match tile_mode_change(tile, (previous, was_on), (mode, now_on)) {
            Some(TileModeChange::Cover) => {
                let siblings = active_tile_siblings(device, &tile_group(device, tile, &self.backend_data.outputs_off), handle);
                let changed = !siblings.is_empty();
                self.cover_tiles(id.device_id, handle, siblings);
                changed
            }
            Some(TileModeChange::Uncover) => self.restore_covered_tiles(id.device_id, handle, Some(tile)),
            _ => false,
        }
    }

    fn restore_covered_tiles(&mut self, node: DrmNode, whole: connector::Handle, as_tile: Option<crate::tiles::Tile>) -> bool {
        let Some(device) = self.backend_data.backends.get_mut(&node) else { return false };
        let mut back = Vec::new();
        let handles = match as_tile {
            Some(tile) => {
                let group = tile_group(device, tile, &self.backend_data.outputs_off);
                device.covered.uncover_as_tiles(whole, tile, &group, &mut device.output_setup)
            }
            None => device.covered.uncover(whole, None),
        };
        for handle in handles {
            let Some(info) = device.drm_scanner.connectors().get(&handle).filter(|info| info.state() == connector::State::Connected) else {
                device.covered.forget(handle);
                continue;
            };
            if let Some(crtc) = device.drm_scanner.crtc_for_connector(&handle) {
                back.push((info.clone(), crtc));
            } else {
                device.output_setup.awaiting_retry.insert(handle);
            }
        }
        let changed = !back.is_empty();
        for (info, crtc) in back {
            self.connector_connected(node, info, crtc);
        }
        changed
    }

    /// Retire one connector without uncovering siblings during a handoff.
    fn remove_connector(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle) -> bool {
        let Some(device) = self.backend_data.backends.get_mut(&node) else { return false };
        device.identifying.remove(&connector.handle());
        device.unidentified.gone(connector.handle());
        device.output_setup.forget(connector.handle());
        device.covered.forget(connector.handle());
        let restore = device.pending_outputs.restore_now(connector.handle(), self.backend_data.displays_off || !device.drm_output_manager.device().is_active());
        let removed = if let Some(pos) = device.non_desktop_connectors.iter().position(|(handle, _)| *handle == connector.handle()) {
            let _ = device.non_desktop_connectors.remove(pos);
            if let Some(leasing_state) = device.leasing_global.as_mut() {
                leasing_state.withdraw_connector(connector.handle());
            }
            false
        } else if let Some(surface) = device.surfaces.remove(&crtc) {
            retire_display(self, &surface.output, |data| &mut data.outputs_off);
            true
        } else {
            false
        };

        if restore {
            self.restore_modifiers(node);
        }
        removed
    }

    fn wake_outputs(&mut self, node: DrmNode) {
        if self.backend_data.displays_off {
            return;
        }
        let Some(device) = self.backend_data.backends.get_mut(&node) else { return };
        if !device.drm_output_manager.device().is_active() {
            return;
        }
        std::mem::take(&mut device.pending_outputs).wake(|step| match step {
            WakeStep::Restore => self.restore_modifiers(node),
            WakeStep::Connect(handle) => {
                let scanner = &self.backend_data.backends[&node].drm_scanner;
                if let Some(info) = scanner.connectors().get(&handle)
                    && info.state() == connector::State::Connected
                    && let Some(crtc) = scanner.crtc_for_connector(&handle)
                {
                    self.connector_connected(node, info.clone(), crtc);
                }
            }
            WakeStep::Settle => self.displays_settled(),
            WakeStep::Draw => self.render(node, None, self.clock.now()),
        });
    }

    fn device_changed(&mut self, node: DrmNode) {
        let device = if let Some(device) = self.backend_data.backends.get_mut(&node) {
            device
        } else {
            return;
        };

        let scan_result = match device.drm_scanner.scan_connectors(device.drm_output_manager.device()) {
            Ok(scan_result) => scan_result,
            Err(err) => {
                tracing::warn!(?err, "Failed to scan connectors");
                return;
            }
        };

        let connectors = device.drm_scanner.connectors();
        retain_connected_waits(&mut device.identifying, |handle| connectors.get(handle).map(connector::Info::state));
        let mut events: Vec<_> = scan_result.into_iter().collect();
        let drm = device.drm_output_manager.device();
        prioritize_whole_tiles(&mut events, |event| {
            let connector = match event {
                DrmScanEvent::Connected { connector, crtc: Some(_) } => connector,
                DrmScanEvent::Changed { connector, crtc: Some(_) } if device.output_setup.retry_on_mode_change(connector.handle(), connector.modes()) => connector,
                _ => return None,
            };
            let tile = crate::tiles::of(drm, connector.handle())?;
            crate::tiles::offers_whole(connector, &tile).then_some(tile)
        });
        let mut left = false;
        for event in events {
            let (change, connector, crtc) = match event {
                DrmScanEvent::Connected { connector, crtc } => (ConnectorChange::Connected, connector, crtc),
                DrmScanEvent::Disconnected { connector, crtc } => (ConnectorChange::Disconnected, connector, crtc),
                DrmScanEvent::Changed { connector, crtc } => (ConnectorChange::ModesChanged, connector, crtc),
            };
            let Some(device) = self.backend_data.backends.get_mut(&node) else { break };
            if matches!(change, ConnectorChange::ModesChanged)
                && let Some(surface) = crtc.and_then(|crtc| device.surfaces.get_mut(&crtc))
                && surface.drm_modes.handle == connector.handle()
            {
                surface.drm_modes.refresh(&surface.output, connector.handle(), connector.modes());
                continue;
            }
            if matches!(change, ConnectorChange::Disconnected) && crtc.is_none() {
                device.covered.forget(connector.handle());
            }
            match device.output_setup.scan_action(change, connector.handle(), crtc, connector.modes()) {
                Some(ConnectorAction::Connect(crtc)) => {
                    self.connector_connected(node, connector, crtc);
                }
                Some(ConnectorAction::Disconnect(crtc)) => {
                    left = true;
                    self.connector_disconnected(node, connector, crtc);
                }
                None => {}
            }
        }

        // (Screens set to mirror, or whose source just left; windows back
        // before their display was found go to it now.)
        self.displays_settled();
        // One left: others on its dock may be leaving without a word.
        if left {
            self.look_again(node, 0);
        }
    }

    /// Have the card looked at again by itself, `LOOKS_AFTER_LEAVING[n]`
    /// from now and then at each time after it (a look already due is
    /// put off for this one: the last display to leave starts them
    /// over). A look that finds another gone starts them over too
    /// (`device_changed`).
    fn look_again(&mut self, node: DrmNode, n: usize) {
        let Some(device) = self.backend_data.backends.get_mut(&node) else { return };
        if let Some((_, timer)) = device.looking_again.take() {
            self.handle.remove(timer);
        }
        let Some(after) = LOOKS_AFTER_LEAVING.get(n).copied() else { return };
        let timer = self.handle.insert_source(Timer::from_duration(after), move |_, _, data| {
            if let Some(device) = data.backend_data.backends.get_mut(&node) {
                device.looking_again = None;
            }
            data.device_changed(node);
            // (Nothing more left: the next look. Something did: they've
            // started over.)
            if data.backend_data.backends.get(&node).is_some_and(|d| d.looking_again.is_none()) {
                data.look_again(node, n + 1);
            }
            TimeoutAction::Drop
        });
        if let (Ok(timer), Some(device)) = (timer, self.backend_data.backends.get_mut(&node)) {
            device.looking_again = Some((n, timer));
        }
    }

    fn device_removed(&mut self, device_id: libc::dev_t, waiting_for_primary: &mut HashSet<libc::dev_t>) {
        // The kernel may already have removed the sysfs entry DrmNode
        // needs. Match the event against the cards we opened.
        self.backend_data.dormant.retain(|node, _| node.dev_id() != device_id);
        let Some(node) = self.backend_data.backends.keys().copied().find(|node| node.dev_id() == device_id) else { return };
        let primary = self.backend_data.primary_gpu;
        let UdevData { backends, gpus, readbacks, .. } = &mut self.backend_data;
        let removed = &backends[&node];
        if let Some(render) = removed.render_node.filter(|_| removed.owns_renderer) {
            for (_, batch) in readbacks.extract_if(.., |(node, _)| *node == render) {
                batch.failed(&self.handle, &mut self.ipc, "the display's GPU went away");
            }
            gpus.as_mut().remove_node(&render);
            // Smithay otherwise keeps the old context for the same render ID.
            let _ = gpus.devices();
        }

        let departing = take_departing_cards(
            backends,
            node,
            primary,
            |b| (b.render_node, b.owns_renderer),
            |render, card| {
                let gbm = card.drm_output_manager.allocator().as_ref().clone();
                if let Err(err) = gpus.as_mut().add_node(render, gbm) {
                    warn!(%render, ?err, "Couldn't register the other controller");
                    return false;
                }
                if let Err(err) = gpus.single_renderer(&render).map(|_| ()) {
                    warn!(%render, ?err, "Couldn't render with the other controller");
                    gpus.as_mut().remove_node(&render);
                    let _ = gpus.devices();
                    return false;
                }
                card.owns_renderer = true;
                true
            },
        );
        for (card, mut backend_data) in departing {
            if card != node {
                waiting_for_primary.insert(card.dev_id());
            }
            // The entire card is going away. Retire even displays whose
            // CRTC the scanner lost, without modesetting the other ports.
            for surface in backend_data.surfaces.values_mut() {
                if let Some(timer) = surface.retest.take() {
                    cancel_look(&self.handle, timer, Instant::now());
                }
                if let Some(timer) = surface.vblank_throttle_timer.take() {
                    cancel_timer(&self.handle, timer);
                }
                retire_display(self, &surface.output, |data| &mut data.outputs_off);
            }
            if let Some(mut leasing_global) = backend_data.leasing_global.take() {
                for &(connector, _) in &backend_data.non_desktop_connectors {
                    leasing_global.withdraw_connector(connector);
                }
                leasing_global.retire_global(&self.handle);
            }

            self.handle.remove(backend_data.registration_token);
            if let Some((_, timer)) = backend_data.looking_again.take() {
                cancel_timer(&self.handle, timer);
            }
            if let Some(timer) = backend_data.unidentified.timer.take() {
                cancel_timer(&self.handle, timer);
            }

            debug!("Dropping device");
        }

        self.displays_settled();
    }

    fn frame_finish(&mut self, dev_id: DrmNode, crtc: crtc::Handle, metadata: &mut Option<DrmEventMetadata>) {
        profiling::scope!("frame_finish", &format!("{crtc:?}"));
        let t = Instant::now();
        self.frame_finish_inner(dev_id, crtc, metadata);
        self.timings.phase("vblank", t);
    }

    fn frame_finish_inner(&mut self, dev_id: DrmNode, crtc: crtc::Handle, metadata: &mut Option<DrmEventMetadata>) {
        let device_backend = match self.backend_data.backends.get_mut(&dev_id) {
            Some(backend) => backend,
            None => {
                error!("Trying to finish frame on non-existent backend {}", dev_id);
                return;
            }
        };

        let surface = match device_backend.surfaces.get_mut(&crtc) {
            Some(surface) => surface,
            None => {
                error!("Trying to finish frame on non-existent crtc {:?}", crtc);
                return;
            }
        };

        if let Some(timer_token) = surface.vblank_throttle_timer.take() {
            self.handle.remove(timer_token);
        }

        // (A display out of the layout for a remote session shows the
        // curtain: its frames are finished too.)
        let id = UdevOutputId { device_id: surface.device_id, crtc };
        let Some((output, frame_duration)) = frame_arrived(&self.space, &self.mirrors, &self.remote_desktop.hidden, &mut self.felt, |o| o.user_data().get::<UdevOutputId>() == Some(&id)) else {
            return;
        };

        let tp = metadata.as_ref().and_then(|metadata| match metadata.time {
            smithay::backend::drm::DrmEventTime::Monotonic(tp) => tp.is_zero().not().then_some(tp),
            smithay::backend::drm::DrmEventTime::Realtime(_) => None,
        });

        let seq = metadata.as_ref().map(|metadata| metadata.sequence).unwrap_or(0);

        let (clock, flags) = if let Some(tp) = tp {
            (tp.into(), wp_presentation_feedback::Kind::Vsync | wp_presentation_feedback::Kind::HwClock | wp_presentation_feedback::Kind::HwCompletion)
        } else {
            (self.clock.now(), wp_presentation_feedback::Kind::Vsync)
        };

        let vblank_remaining_time = surface.last_presentation_time.map(|last_presentation_time| frame_duration.saturating_sub(Time::elapsed(&last_presentation_time, clock)));

        if let Some(vblank_remaining_time) = vblank_remaining_time
            && vblank_remaining_time > frame_duration / 2
        {
            static WARN_ONCE: Once = Once::new();
            WARN_ONCE.call_once(|| warn!("display running faster than expected, throttling vblanks and disabling HwClock"));
            let throttled_time = tp.map(|tp| tp.saturating_add(vblank_remaining_time)).unwrap_or(Duration::ZERO);
            let throttled_metadata = DrmEventMetadata { sequence: seq, time: DrmEventTime::Monotonic(throttled_time) };
            let timer_token = self
                .handle
                .insert_source(Timer::from_duration(vblank_remaining_time), move |_, _, data| {
                    data.frame_finish(dev_id, crtc, &mut Some(throttled_metadata));
                    TimeoutAction::Drop
                })
                .expect("failed to register vblank throttle timer");
            surface.vblank_throttle_timer = Some(timer_token);
            return;
        }
        surface.last_presentation_time = Some(clock);
        // The frame on its way is up: on time, or a vblank late (dropped).
        if let Some(drop) = surface.pacing.presented(clock, frame_duration)
            && crate::frames::capture()
        {
            let held = self.timings.take_slowest().map(|(what, t)| format!("{what} {:.1} ms", t.as_secs_f64() * 1e3)).unwrap_or_else(|| "nothing".into());
            self.timings.watch_quietly();
            warn!(
                target: "frames",
                output = output.name(),
                late_ms = format_args!("{:.1}", drop.late.as_secs_f64() * 1e3),
                drew_ms = format_args!("{:.1}", drop.took.as_secs_f64() * 1e3),
                budget_ms = format_args!("{:.1}", drop.budget.as_secs_f64() * 1e3),
                parts = %drop.parts_text(),
                held = %held,
                "a frame dropped"
            );
        }

        // A flip can release a waiting frame for submission here.
        let submitted = Instant::now();
        let submit_result = surface.drm_output.frame_submitted();
        self.timings.phase("drm frame_submitted", submitted);

        // What the frame showed of watched windows, told once the rest is
        // done with this display.
        let mut sight = None;
        let error = match submit_result.map_err(Into::<SwapBuffersError>::into) {
            Ok(user_data) => {
                if let Some((mut feedback, drawn)) = user_data.flatten() {
                    feedback.presented(clock, Refresh::fixed(frame_duration), seq as u64, flags);
                    sight = Some(drawn);
                }
                None
            }
            Err(err) => {
                warn!(output = output.name(), crtc = ?crtc, "Error during rendering: {:?}", err);
                // A frame that couldn't be put on a display is reason to
                // doubt it's there: its card looked at again, once in ten
                // seconds however many frames fail (a look is a probe of
                // every connector, on this thread).
                if !matches!(err, SwapBuffersError::AlreadySwapped) && surface.doubted.is_none_or(|at| at.elapsed() > Duration::from_secs(10)) {
                    surface.doubted = Some(Instant::now());
                    let _ = self.handle.insert_source(Timer::from_duration(Duration::from_millis(300)), move |_, _, data| {
                        data.device_changed(dev_id);
                        TimeoutAction::Drop
                    });
                }
                Some(err)
            }
        };

        let schedule_render = || {
            let next_frame_target = clock + frame_duration;

            // What are we trying to solve by introducing a delay here:
            //
            // Basically it is all about latency of client provided buffers.
            // A client driven by frame callbacks will wait for a frame callback
            // to repaint and submit a new buffer. As we send frame callbacks
            // as part of the repaint in the compositor the latency would always
            // be approx. 2 frames. By introducing a delay before we repaint in
            // the compositor we can reduce the latency to approx. 1 frame + the
            // remaining duration from the repaint to the next VBlank.
            //
            // With the delay it is also possible to further reduce latency if
            // the client is driven by presentation feedback. As the presentation
            // feedback is directly sent after a VBlank the client can submit a
            // new buffer during the repaint delay that can hit the very next
            // VBlank, thus reducing the potential latency to below one frame.
            //
            // Choosing a good delay is a topic on its own so we just implement
            // a simple strategy here. We just split the duration between two
            // VBlanks into two steps, one for the client repaint and one for the
            // compositor repaint. Theoretically the repaint in the compositor should
            // be faster so we give the client a bit more time to repaint. On a typical
            // modern system the repaint in the compositor should not take more than 2ms
            // so this should be safe for refresh rates up to at least 120 Hz. For 120 Hz
            // this results in approx. 3.33ms time for repainting in the compositor.
            // A too big delay could result in missing the next VBlank in the compositor.
            //
            // A more complete solution could work on a sliding window analyzing past repaints
            // and do some prediction for the next repaint.
            //
            // (Olo: that is frames.rs. The split is this display's own,
            // from what its last frames cost and whether they made their
            // vblank; 60/40 when its frames are cheap.)
            let repaint_delay = surface.pacing.delay(frame_duration);

            // (A display composed by its own GPU copies nothing: paced as
            // any. One without a GPU of its own gets the primary's frame
            // copied.)
            let timer = if surface.render_node.is_none() {
                // However, if we need to do a copy, that might not be enough.
                // (And without actual comparison to previous frames we cannot really know.)
                // So lets ignore that in those cases to avoid thrashing performance.
                trace!("scheduling repaint timer immediately on {:?}", crtc);
                Timer::immediate()
            } else {
                trace!("scheduling repaint timer with delay {:?} on {:?}", repaint_delay, crtc);
                Timer::from_duration(repaint_delay)
            };

            self.handle
                .insert_source(timer, move |_, _, data| {
                    if let Some(s) = data.backend_data.backends.get_mut(&dev_id).and_then(|b| b.surfaces.get_mut(&crtc)) {
                        s.pacing.expect(next_frame_target);
                    }
                    data.render(dev_id, Some(crtc), next_frame_target);
                    TimeoutAction::Drop
                })
                .expect("failed to schedule frame timer");
        };
        finish_vblank(error, || surface.drm_output.reset_buffers(), schedule_render);
        if let Some(drawn) = sight {
            self.sight_presented(drawn, clock.into());
        }
    }

    // If crtc is `Some()`, render it, else render all crtcs
    fn render(&mut self, node: DrmNode, crtc: Option<crtc::Handle>, frame_target: Time<Monotonic>) {
        let t = Instant::now();
        self.render_inner(node, crtc, frame_target);
        self.timings.phase("look (whole)", t);
    }

    fn render_inner(&mut self, node: DrmNode, crtc: Option<crtc::Handle>, frame_target: Time<Monotonic>) {
        let device_backend = match self.backend_data.backends.get_mut(&node) {
            Some(backend) => backend,
            None => {
                error!("Trying to render on non-existent backend {}", node);
                return;
            }
        };

        // A queued timer can outlive a pause. Wait for activation
        // instead of retrying an inactive card every frame.
        if !device_backend.drm_output_manager.device().is_active() {
            return;
        }
        if let Some(crtc) = crtc {
            self.render_surface(node, crtc, frame_target);
        } else {
            let crtcs: Vec<_> = device_backend.surfaces.keys().copied().collect();
            for crtc in crtcs {
                self.render_surface(node, crtc, frame_target);
            }
        };
    }

    fn render_surface(&mut self, node: DrmNode, crtc: crtc::Handle, frame_target: Time<Monotonic>) {
        profiling::scope!("render_surface", &format!("{crtc:?}"));
        if self.backend_data.displays_off {
            return;
        }

        let screen = if let Some(output) = self.space.outputs().chain(self.mirrors.iter()).find(|o| o.user_data().get::<UdevOutputId>() == Some(&UdevOutputId { device_id: node, crtc })) {
            output.clone()
        } else if let Some(output) = self.remote_desktop.hidden.iter().find(|o| o.user_data().get::<UdevOutputId>() == Some(&UdevOutputId { device_id: node, crtc })) {
            // Out of the layout for a remote session: the curtain, or
            // nothing. (Nothing on one switched off: a frame would turn
            // it on.)
            let output = output.clone();
            if self.remote_desktop.curtained(&output) && !self.backend_data.outputs_off.contains(&output.name()) {
                self.render_curtain(node, crtc, &output);
            }
            return;
        } else {
            // somehow we got called with an invalid output
            return;
        };
        // Switched off by itself (the panel at the bottom of its
        // brightness): nothing is drawn on it. (What mirrors it draws.)
        if self.backend_data.outputs_off.contains(&screen.name()) {
            return;
        }
        // (Something of ours moving: it doesn't rest.)
        let awake = self.keeps_awake();
        // A mirror draws its source's frame, fitted to its own mode.
        let source = crate::render::mirror_source(&screen);
        let fit = source.as_ref().map(|s| crate::render::fit_outputs(&screen, s, &self.space));
        let mirroring = fit.is_some();
        let output = source.unwrap_or(screen);

        let t = Instant::now();
        self.pre_repaint(&output, frame_target);
        self.timings.phase("pre_repaint", t);
        let desktop_color = self.desktop_color(&output);
        let twitcher = self.twitcher_entries();
        let output_geo = self.space.output_geometry(&output).unwrap_or_default();
        let output_size = output_geo.size;
        // The windows whose shares this frame draws (only while one waits).
        let here = if self.captures.pending() && (!mirroring || self.backend_data.outputs_off.contains(&output.name())) { self.capture_windows_on(&output, self.lock.locked()) } else { Vec::new() };
        let desk = if self.captures.workspace_pending() { self.capture_desk(&output) } else { Default::default() };
        // What this frame shows of the windows programs watch (nothing
        // while none does; a mirror's frames don't count).
        let sight = if mirroring { Default::default() } else { self.sight_drawn(&output) };

        let device = if let Some(device) = self.backend_data.backends.get_mut(&node) {
            device
        } else {
            return;
        };

        let surface = if let Some(surface) = device.surfaces.get_mut(&crtc) {
            surface
        } else {
            return;
        };
        // Looking now: a look due later isn't wanted.
        let now = Instant::now();
        if let Some(t) = surface.retest.take() {
            cancel_look(&self.handle, t, now);
        }
        surface.last_look = Some(now);
        // (Resting till now, and not woken: its every-so-often look.)
        let was_asleep = std::mem::replace(&mut surface.asleep, false);
        let mut resting = false;

        let start = Instant::now();

        // Each display is composed by the GPU wired to it (a hybrid laptop:
        // the built-in panel and USB-C ports by Intel's, the HDMI port by
        // NVIDIA's): no display's frame crosses between GPUs. Only a device
        // that can't render (a USB display adapter) has its frames composed
        // on the primary GPU and copied over. A window's buffer from
        // another GPU is copied to this one as it's imported
        // (`single_renderer` has the others; HACKING, "A window drawn by
        // one GPU, shown by another").
        let primary_gpu = self.backend_data.primary_gpu;
        let render_node = surface.render_node.unwrap_or(primary_gpu);
        let mut renderer = self.backend_data.gpus.single_renderer(&render_node).unwrap();

        let locked = self.lock.locked();
        let shots_from = std::time::Instant::now();
        let mut pending = Vec::new();
        let shots = display_shots(&mut self.ipc, &surface.output, &output, &self.backend_data.outputs_off, |_, shot, target, scene| {
            let overlays = if locked { crate::lock::elements(&self.lock, &mut renderer, scene) } else { Vec::new() };
            pending.push(crate::screenshot::start::<_, smithay::backend::renderer::gles::GlesTexture>(
                shot,
                &mut renderer,
                target,
                &self.space,
                overlays,
                self.overview.as_ref(),
                desktop_color,
                locked,
                (self.pointer.current_location(), crate::cursor::pictured(&crate::saver::shown_cursor(&self.saver, &self.cursor_status))),
            ));
        });
        if shots > 0 {
            submit_shots(&self.handle, &mut self.backend_data.readbacks, &mut self.ipc, render_node, &mut renderer, pending);
            self.timings.phase("screenshot", shots_from);
        }
        crate::render::let_go_of_kept_target();
        // Frames programs asked for (screen sharing).
        self.captures.finish();
        if self.captures.pending() || self.captures.has_cursors() {
            let pointer = (self.pointer.current_location(), crate::saver::shown_cursor(&self.saver, &self.cursor_status));
            let now = self.clock.now().into();
            let (space, overview, lock) = (&self.space, self.overview.as_ref(), &self.lock);
            for target in capture_outputs(&surface.output, &output, &self.backend_data.outputs_off) {
                let on_output = |id| *target == output && here.contains(&id);
                if self.captures.wanted(target, on_output) {
                    let parked = self.parked.0.borrow();
                    self.captures.take(&mut renderer, target, now, on_output, |renderer, what, cursor| {
                        let overlays = if locked && !matches!(what, crate::capture::Target::Window(_)) { crate::lock::elements(lock, renderer, &output) } else { Vec::new() };
                        crate::capture::picture(renderer, target, space, &parked, &desk, what, locked, || (overlays, overview, desktop_color, cursor.then_some((pointer.0, &pointer.1))))
                    });
                }
                if self.captures.has_cursors() {
                    self.captures.cursors(&mut renderer, target, output_geo.to_f64(), now, pointer.0, &pointer.1);
                }
            }
        }
        let overlays: Vec<CustomRenderElements<_>> = if locked {
            // (Never the veil over the lock screen, nor after it.)
            self.veil = None;
            crate::lock::elements(&self.lock, &mut renderer, &output)
        } else {
            let scale = output.current_scale().fractional_scale();
            let mut overlays: Vec<CustomRenderElements<_>> = self.hints.elements(&mut renderer, output_geo, scale).into_iter().map(CustomRenderElements::Overlay).collect();
            overlays.extend(twitcher.into_iter().flat_map(|shown| self.twitcher.elements(&mut renderer, &shown, &output.name(), output_size, scale)).map(CustomRenderElements::Overlay));
            overlays.extend(crate::private::shared_rings(&output, &self.space, &self.shared_windows).into_iter().map(CustomRenderElements::Warm));
            // "Upgrading Olo", in front of all, while a restart's windows
            // come back.
            let (displays, back) = (self.space.outputs().filter(|o| o.current_mode().is_some()).count(), self.space.elements().count());
            let shell = crate::veil::shell_up(&self.space);
            let (veiled, again) = crate::veil::frame(&mut self.veil, false, displays, back, shell, &mut renderer, &output);
            overlays.splice(0..0, veiled);
            if again {
                let _ = self.handle.insert_source(smithay::reexports::calloop::timer::Timer::immediate(), |_, _, state| {
                    state.backend_data.wake(None);
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                });
            }
            overlays
        };

        // The built-in cursor this pointer shows, at this screen's scale.
        let pointer_scale = output.current_scale().fractional_scale();
        let icon = crate::cursor::named(&self.cursor_status).unwrap_or(smithay::input::pointer::CursorIcon::Default);
        let pointer_image = crate::cursor::buffer(icon, pointer_scale);

        // The pointer drawn where it will be at this frame's vblank
        // (`cursor::Track`), kept on this display.
        let pointer_drawn = {
            let now = self.pointer.current_location();
            let ahead = self.pointer_track.at(Duration::from(frame_target), now);
            if output_geo.to_f64().contains(now) {
                let g = output_geo.to_f64();
                let drawn = Point::from((ahead.x.clamp(g.loc.x, g.loc.x + g.size.w - 1.0), ahead.y.clamp(g.loc.y, g.loc.y + g.size.h - 1.0)));
                let (age, interval) = self.pointer_track.last().map_or((0, 0), |(t1, dt)| (Duration::from(frame_target).as_micros() as i64 - t1.as_micros() as i64, dt.as_micros() as u64));
                surface.pacing.pointer_drawn(olo_protocol::PointerFrame {
                    vblank_us: Duration::from(frame_target).as_micros() as u64,
                    real: (now.x, now.y),
                    drawn: (drawn.x, drawn.y),
                    report_age_us: age,
                    report_interval_us: interval,
                });
                drawn
            } else {
                now
            }
        };
        let result = render_surface(
            surface,
            &mut renderer,
            &self.space,
            &output,
            pointer_drawn,
            &pointer_image,
            &mut self.backend_data.pointer_element,
            &self.dnd_icon,
            &mut self.cursor_status,
            // (Hidden while a finger is the pointer, too.)
            self.saver.running() || self.touch_hides_pointer,
            self.overview.as_ref(),
            desktop_color,
            overlays,
            locked,
            fit,
            sight,
        );
        let took = start.elapsed();
        self.timings.frame(&output.name(), took);
        // (A key or a click followed to the display: its program's
        // drawing went into this frame, if it shows here.)
        if matches!(&result, Ok((true, ..))) {
            crate::state::felt_framed(&mut self.felt, &self.space, &output);
        }
        if let Some(checks) = &self.backend_data.dmabuf_checks {
            checks.frame_done();
        }
        let parts = crate::render::take_parts();
        for (name, d) in &parts {
            self.timings.add(name, *d);
        }
        let reschedule = match result {
            Ok((has_rendered, states, cursor_on_plane)) => {
                surface.pacing.drawn(took, &parts, has_rendered);
                // What went to a plane of its own and what had to be
                // drawn, and why (Activity Monitor ▸ Displays).
                let scanout = crate::frames::scanout_summary(&states);
                if scanout != surface.pacing.scanout {
                    if crate::frames::capture() {
                        info!(target: "frames", output = output.name(), scanout = %scanout, "scan-out changed");
                    }
                    surface.pacing.scanout = scanout;
                }
                // Where the pointer's plane is, for the input thread to move
                // it from while the loop is held: a display's own cursor
                // plane, with the pointer where this frame drew it; none
                // while a mirror shows this display (its cursor wouldn't
                // follow) or only the loop may move the pointer.
                if let Some(thread) = &self.backend_data.input_thread {
                    let movable = cursor_on_plane && surface.real_cursor_plane && !surface.planes_refused && !mirroring && self.mirrors.is_empty();
                    let place = movable.then(|| surface.drm_output.with_compositor(|c| c.cursor_plane())).flatten();
                    let held = self.pointer_constrained || self.touch_hides_pointer || self.dnd_icon.is_some();
                    let mut view = thread.view.lock().unwrap_or_else(|e| e.into_inner());
                    match place {
                        Some((_, dst)) if !held => {
                            let place = crate::input_thread::Place {
                                output: output_geo,
                                scale: output.current_scale().fractional_scale(),
                                transform: output.current_transform(),
                                dst: dst.loc,
                                at: pointer_drawn,
                            };
                            view.plane = Some(crate::input_thread::Plane { fd: device.drm_output_manager.device().device_fd().clone(), crtc, place });
                        }
                        _ => {
                            if held || view.plane.as_ref().is_some_and(|p| p.crtc == crtc) {
                                view.plane = None;
                            }
                        }
                    }
                }
                if cursor_on_plane != surface.pacing.cursor_plane {
                    surface.pacing.cursor_plane = cursor_on_plane;
                    static FIRST: Once = Once::new();
                    if cursor_on_plane && !FIRST.is_completed() {
                        FIRST.call_once(|| info!(output = output.name(), "the pointer is on a plane of the display's own: moving it draws nothing"));
                    } else {
                        debug!(output = output.name(), on_plane = cursor_on_plane, "the pointer's plane");
                    }
                }
                let dmabuf_feedback = surface.dmabuf_feedback.clone();
                // (A resting look that found only the keep-warm pixel
                // changed rests on.)
                let new = has_rendered && !(was_asleep && crate::render::warm_changed(&output)) || crate::wallpaper::coming(&output) || awake;
                surface.idle_frames = if new { 0 } else { surface.idle_frames.saturating_add(1) };
                resting = surface.idle_frames >= crate::render::IDLE_FRAMES && crate::render::rests(true);
                if new && was_asleep {
                    // Something changed without waking it (worth a wake).
                    debug!(output = output.name(), "a resting display found something new at its look");
                }
                let t = Instant::now();
                self.post_repaint(&output, dmabuf_feedback, &states);
                self.timings.phase("post_repaint", t);
                !has_rendered
            }
            Err(err) => {
                warn!("Error during rendering: {:#?}", err);
                match err {
                    SwapBuffersError::AlreadySwapped => false,
                    // Nothing was queued, so no VBlank will come to drive the
                    // next frame: try again in a frame, from scratch. A flip
                    // refused with EBUSY (the previous master's last flip, or
                    // our own modeset, still in flight) would otherwise leave
                    // the screen black for good.
                    SwapBuffersError::TemporaryFailure(_) => {
                        surface.drm_output.reset_buffers();
                        true
                    }
                    SwapBuffersError::ContextLost(err) => match err.downcast_ref::<DrmError>() {
                        // The driver refused the commit (EINVAL from
                        // apple-drm for a plane off the screen): not the
                        // end of the loop. Start the surface over and
                        // draw again; whoever watches loses a frame, not
                        // the desktop.
                        Some(DrmError::Access(_)) => {
                            if surface.planes_refused {
                                warn!(output = output.name(), "the display refused the frame's commit again, with nothing on a plane; drawing it again from scratch");
                            } else {
                                warn!(output = output.name(), "the display refused the frame's commit: from now on everything on it is drawn into the frame, the pointer too");
                                surface.planes_refused = true;
                            }
                            surface.drm_output.reset_buffers();
                            true
                        }
                        Some(DrmError::TestFailed(_)) => {
                            // reset the complete state, disabling all connectors and planes in case we hit a test failed
                            // most likely we hit this after a tty switch when a foreign master changed CRTC <-> connector bindings
                            // and we run in a mismatch
                            device.drm_output_manager.device_mut().reset_state().expect("failed to reset drm device");
                            true
                        }
                        _ => panic!("Rendering loop lost: {err}"),
                    },
                }
            }
        };

        if reschedule {
            let output_refresh = match output.current_mode() {
                Some(mode) => mode.refresh,
                None => return,
            };

            // If reschedule is true we either hit a temporary failure or more likely rendering
            // did not cause any damage on the output. In this case we just re-schedule a repaint
            // after approx. one frame to re-test for damage; after `IDLE_FRAMES` of
            // nothing new, it rests: until `rest_for`, or when woken.
            let (next_frame_target, reschedule_timeout) = if resting {
                let rest = crate::render::rest_for();
                (frame_target + rest, rest)
            } else {
                let next = frame_target + Duration::from_micros(1_000_000_000 / output_refresh as u64);
                (next, Duration::from(next).saturating_sub(self.clock.now().into()))
            };
            trace!("reschedule repaint timer with delay {:?} on {:?}", reschedule_timeout, crtc,);
            let token = schedule_look(&self.handle, node, crtc, Timer::from_duration(reschedule_timeout), Some(next_frame_target));
            if let Some(s) = self.backend_data.backends.get_mut(&node).and_then(|b| b.surfaces.get_mut(&crtc)) {
                s.retest = token;
                s.asleep = resting;
            }
        } else {
            let elapsed = start.elapsed();
            tracing::trace!(?elapsed, "rendered surface");
        }

        profiling::finish_frame!();
    }
}

impl AnvilState<UdevData> {
    /// The curtain on `output`, one of the computer's own displays out of
    /// the layout while a remote device has the session: who is
    /// connected, over black, and nothing else (no pointer, no window).
    /// Drawn again only when woken (what it says changed).
    fn render_curtain(&mut self, node: DrmNode, crtc: crtc::Handle, output: &Output) {
        let words = self.curtain_words();
        let primary_gpu = self.backend_data.primary_gpu;
        let Some(surface) = self.backend_data.backends.get_mut(&node).and_then(|d| d.surfaces.get_mut(&crtc)) else { return };
        if let Some(t) = surface.retest.take() {
            cancel_look(&self.handle, t, Instant::now());
        }
        surface.last_look = Some(Instant::now());
        surface.asleep = true;
        let Ok(mut renderer) = (match surface.render_node {
            Some(own) => self.backend_data.gpus.single_renderer(&own),
            None => self.backend_data.gpus.single_renderer(&primary_gpu),
        }) else {
            return;
        };
        let elements: Vec<crate::render::FrameElements<_, WindowRenderElement<_>>> =
            self.remote_desktop.curtain_elements(&mut renderer, output, &words).into_iter().map(|e| crate::render::FrameElements::Normal(OutputRenderElements::Custom(e))).collect();
        surface.follow_scene(None);
        let draw = Instant::now();
        let result = surface.drm_output.render_frame(&mut renderer, &elements, smithay::backend::renderer::Color32F::BLACK, FrameFlags::DEFAULT);
        crate::render::part("drm render_frame", draw);
        match result {
            Ok(r) if !r.is_empty => {
                let queued = Instant::now();
                let result = surface.drm_output.queue_frame(None);
                crate::render::part("drm queue_frame", queued);
                if let Err(e) = result {
                    warn!(output = output.name(), ?e, "remote desktop: the curtain couldn't be shown");
                }
            }
            Ok(_) => {}
            Err(e) => {
                warn!(output = output.name(), ?e, "remote desktop: the curtain couldn't be drawn");
                surface.drm_output.reset_buffers();
            }
        }
        // The curtain returns before the normal frame collects these parts.
        for (name, took) in crate::render::take_parts() {
            self.timings.add(name, took);
        }
    }
}

/// A cursor plane can reuse the same image when only its position changes.
/// Opposite edges can crop it to the same size but show different rows.
/// Compose the clipped pointer so the renderer samples the right rows.
fn drm_frame_flags<R, E>(fit: Option<Fit>, elements: &[FrameElements<R, E>]) -> FrameFlags
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: 'static,
    E: RenderElement<R>,
{
    let mut flags = FrameFlags::DEFAULT;
    if fit.is_some_and(|f| f.clip.is_some()) && elements.iter().any(|e| matches!(e, FrameElements::Clipped(c) if c.kind() == Kind::Cursor)) {
        flags.remove(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
    }
    flags
}

#[allow(clippy::too_many_arguments)]
#[profiling::function]
fn render_surface<'a>(
    surface: &'a mut SurfaceData,
    renderer: &mut UdevRenderer<'a>,
    space: &Space<WindowElement>,
    output: &Output,
    pointer_location: Point<f64, Logical>,
    pointer_image: &(MemoryRenderBuffer, std::sync::Arc<crate::cursor::Image>),
    pointer_element: &mut PointerElement,
    dnd_icon: &Option<DndIcon>,
    cursor_status: &mut CursorImageStatus,
    // While the screen saver runs (`saver::shown_cursor`).
    pointer_hidden: bool,
    overview: Option<&crate::overview::Overview>,
    desktop_color: smithay::backend::renderer::Color32F,
    overlays: Vec<CustomRenderElements<UdevRenderer<'a>>>,
    locked: bool,
    fit: Option<crate::render::Fit>,
    // What the frame shows of watched windows, kept with it until it is
    // presented.
    mut sight: crate::surface_sight::Drawn,
    // (Drawn anything, each element's state, the pointer went on the
    // cursor plane.)
) -> Result<(bool, RenderElementStates, bool), SwapBuffersError> {
    let output_geometry = space.output_geometry(output).unwrap();
    let scale = Scale::from(output.current_scale().fractional_scale());

    let mut custom_elements: Vec<CustomRenderElements<_>> = Vec::new();

    if output_geometry.to_f64().contains(pointer_location) {
        let cursor_pos = pointer_location - output_geometry.loc.to_f64();

        // set cursor
        pointer_element.set_buffer(pointer_image.0.clone(), &pointer_image.1);

        // draw the cursor as relevant
        {
            // reset the cursor if the surface is no longer alive
            let mut reset = false;
            if let CursorImageStatus::Surface(ref surface) = *cursor_status {
                reset = !surface.alive();
            }
            if reset {
                *cursor_status = CursorImageStatus::default_named();
            }

            pointer_element.set_status(if pointer_hidden { CursorImageStatus::Hidden } else { cursor_status.clone() });
        }

        let hotspot = crate::cursor::hotspot(cursor_status, scale.x, Some(&pointer_image.1));
        custom_elements.extend(pointer_element.render_elements(renderer, (cursor_pos.to_physical(scale) - hotspot).to_i32_round(), scale, 1.0));

        // draw the dnd icon if applicable
        {
            if let Some(icon) = dnd_icon.as_ref() {
                let dnd_icon_pos = (cursor_pos + icon.offset.to_f64()).to_physical(scale).to_i32_round();
                if icon.surface.alive() {
                    custom_elements.extend(AsRenderElements::<UdevRenderer<'a>>::render_elements(&SurfaceTree::from_surface(&icon.surface), renderer, dnd_icon_pos, scale, 1.0));
                }
            }
        }
    }

    // Twitcher (or the lock screen) sits under the pointer, over everything else.
    custom_elements.extend(overlays);

    #[cfg(feature = "debug")]
    if let Some(element) = surface.fps_element.as_mut() {
        element.update_fps(surface.fps.avg().round() as u32);
        surface.fps.tick();
        custom_elements.push(CustomRenderElements::Fps(element.clone()));
    }

    let t = Instant::now();
    let (elements, clear_color) = output_elements(output, space, custom_elements, renderer, overview, desktop_color, locked);
    let elements = crate::render::frame(elements, fit);
    crate::render::part("gather (all)", t);
    let t = Instant::now();

    let frame_mode = if surface.disable_direct_scanout || surface.planes_refused { FrameFlags::empty() } else { drm_frame_flags(fit, &elements) };
    let failed = |err| {
        crate::render::part("drm render_frame", t);
        match err {
            smithay::backend::drm::compositor::RenderFrameError::PrepareFrame(err) => SwapBuffersError::from(err),
            smithay::backend::drm::compositor::RenderFrameError::RenderFrame(OutputDamageTrackerError::Rendering(err)) => SwapBuffersError::from(err),
            _ => unreachable!(),
        }
    };
    // How its colours are drawn (`color`): plain; converted into a wide
    // display's gamut (clients' buffers not straight to a plane then, as
    // they'd show unconverted; the pointer, grey and black, still may);
    // or composed for HDR and encoded into its signal.
    // (The screen's own: a mirror draws its source's picture in its own
    // colours.)
    let drawing = crate::color::drawing(&surface.output);
    if !matches!(drawing, crate::color::Drawing::Hdr { .. }) {
        surface.hdr = None;
        surface.follow_scene(fit.map(|_| scale));
    } else {
        // HDR measures the scene in its blending pass. DRM sees the encoded frame.
        surface.follow_scene(None);
    }
    // The pointer on the cursor plane is scanned out as its pixels are,
    // never through the renderer: copied into the display's colours
    // (its PQ signal in HDR, its gamut when converted).
    let cursor_color = match drawing {
        crate::color::Drawing::Plain => None,
        crate::color::Drawing::Sdr(target) => Some(target),
        crate::color::Drawing::Hdr { signal, .. } => Some(signal),
    };
    if surface.cursor_color != Some(cursor_color) {
        surface.cursor_color = Some(cursor_color);
        surface.drm_output.with_compositor(|c| c.set_cursor_pixels(cursor_color.map(crate::color::cursor_pixels)));
    }
    let (rendered, states, cursor_on_plane) = match drawing {
        crate::color::Drawing::Plain | crate::color::Drawing::Sdr(_) => {
            let (target, mode) = match drawing {
                crate::color::Drawing::Sdr(t) => (Some(t), frame_mode & FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT),
                _ => (None, frame_mode),
            };
            AsMut::<GlesRenderer>::as_mut(renderer).set_color_target(target);
            let r = surface.drm_output.render_frame(renderer, &elements, clear_color, mode);
            AsMut::<GlesRenderer>::as_mut(renderer).set_color_target(None);
            r.map(|render_frame_result| {
                #[cfg(feature = "renderer_sync")]
                if let PrimaryPlaneElement::Swapchain(element) = render_frame_result.primary_element {
                    element.sync.wait();
                }
                crate::render::frame_done(!render_frame_result.is_empty);
                crate::render::part("drm render_frame", t);
                (!render_frame_result.is_empty, render_frame_result.states, render_frame_result.cursor_element.is_some())
            })
            .map_err(failed)?
        }
        crate::color::Drawing::Hdr { blend, signal } => {
            let mode = surface.output.current_mode().map(|m| m.size).unwrap_or_default();
            let size = surface.output.current_transform().transform_size(mode);
            if surface.hdr.as_ref().is_none_or(|h| h.size() != size) {
                let texture: smithay::backend::renderer::gles::GlesTexture =
                    smithay::backend::renderer::Offscreen::<smithay::backend::renderer::gles::GlesTexture>::create_buffer(renderer, Fourcc::Abgr16161616f, (size.w, size.h).into())
                        .map_err(|e| SwapBuffersError::TemporaryFailure(Box::new(e)))?;
                surface.hdr = Some(crate::color::HdrFrame::new(texture, size, scale.x));
                surface.drm_output.reset_buffers();
            }
            let hdr = surface.hdr.as_mut().expect("made above");
            hdr.set_scale(scale.x);
            // The pointer isn't composed: it goes to the display with the
            // encoded frame, onto its cursor plane (its pixels encoded into
            // the signal as they're copied there: `cursor_pixels`), so
            // moving it draws nothing; where the plane can't hold it (a
            // client's cursor), drawn over the frame, encoded as it's
            // drawn. (It's in front already, but for the keep-warm pixel.
            // A mirror's frame composes its source's pointer with the
            // rest.)
            let (pointer, rest): (Vec<_>, Vec<_>) =
                elements.into_iter().partition(|e| matches!(e, crate::render::FrameElements::Normal(OutputRenderElements::Custom(CustomRenderElements::Pointer(_)))));
            // Composed into the blending buffer (what changed)...
            AsMut::<GlesRenderer>::as_mut(renderer).set_color_target(Some(blend));
            let composed = match smithay::backend::renderer::Bind::bind(renderer, &mut hdr.texture) {
                Ok(mut fb) => hdr.tracker.render_output(renderer, &mut fb, 1, &rest, clear_color).map(|r| (r.damage.cloned(), r.states)).map_err(|e| SwapBuffersError::TemporaryFailure(Box::new(e))),
                Err(e) => Err(SwapBuffersError::TemporaryFailure(Box::new(e))),
            };
            let (damage, mut states) = match composed {
                Ok(c) => c,
                Err(e) => {
                    AsMut::<GlesRenderer>::as_mut(renderer).set_color_target(None);
                    return Err(e);
                }
            };
            hdr.drawn(damage.as_ref());
            // ...and that encoded into the display's signal, the pointer
            // over it.
            AsMut::<GlesRenderer>::as_mut(renderer).set_color_target(Some(signal));
            let signal_elements: Vec<HdrSignalElements<'_>> = pointer.into_iter().map(HdrSignalElements::Pointer).chain([HdrSignalElements::Hdr(hdr.element())]).collect();
            let r = surface.drm_output.render_frame(renderer, &signal_elements, smithay::backend::renderer::Color32F::BLACK, frame_mode & FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
            AsMut::<GlesRenderer>::as_mut(renderer).set_color_target(None);
            let r = r.map_err(failed)?;
            crate::render::frame_done(!r.is_empty);
            crate::render::part("drm render_frame", t);
            // (The pointer's state with the rest's: a client's cursor
            // surface is told where it showed.)
            states.states.extend(r.states.states);
            (!r.is_empty, states, r.cursor_element.is_some())
        }
    };

    // Only from a frame that was drawn. One with nothing new (an idle
    // screen, every frame) reports nothing as presented, and every window
    // on the screen would lose it as its primary output: Smithay then
    // sends their frame callbacks once a second, and an idle window of
    // Olo's (which scrolls in its frames) barely scrolled when the wheel
    // or the touchpad turned over it, until something on that screen drew
    // (a click). Nothing on screen changed, so what showed where stands.
    if rendered {
        update_primary_scanout_output(space, output, dnd_icon, cursor_status, &states);
    }

    if rendered {
        let output_presentation_feedback = take_presentation_feedback(output, space, &states);
        // (A watched window counts as seen only where this frame drew it:
        // the states of the path taken, HDR's composition's with them.)
        sight.confirm(&states);
        let queued = Instant::now();
        let result = surface.drm_output.queue_frame(Some((output_presentation_feedback, sight)));
        crate::render::part("drm queue_frame", queued);
        result.map_err(Into::<SwapBuffersError>::into)?;
    }

    Ok((rendered, states, cursor_on_plane))
}

smithay::backend::renderer::element::render_elements! {
    /// An HDR display's frame as it goes to the display: the pointer
    /// (onto its cursor plane, else drawn over), then HDR's blending
    /// buffer encoded into the signal.
    HdrSignalElements<='a, UdevRenderer<'a>>;
    Pointer=crate::render::FrameElements<UdevRenderer<'a>, WindowRenderElement<UdevRenderer<'a>>>,
    Hdr=crate::color::HdrElement,
}

// HDR's blending buffer drawn into a display's signal, by the GLES
// frame under the multi-GPU one.
impl<'a> smithay::backend::renderer::element::RenderElement<UdevRenderer<'a>> for crate::color::HdrElement {
    fn draw(
        &self,
        frame: &mut <UdevRenderer<'a> as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: smithay::utils::Rectangle<f64, smithay::utils::Buffer>,
        dst: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
        damage: &[smithay::utils::Rectangle<i32, smithay::utils::Physical>],
        opaque_regions: &[smithay::utils::Rectangle<i32, smithay::utils::Physical>],
        _cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), <UdevRenderer<'a> as smithay::backend::renderer::RendererSuper>::Error> {
        self.draw_gles(frame.as_mut(), src, dst, damage, opaque_regions).map_err(smithay::backend::renderer::multigpu::Error::Render)
    }
}

/// Move windows while the display is still mapped. After unmapping it,
/// move Deskbar and the desktop to the new main display.
fn retire_display<B: Backend + 'static>(state: &mut AnvilState<B>, output: &Output, outputs_off: impl FnOnce(&mut B) -> &mut std::collections::HashSet<String>) {
    if state.space.outputs().any(|o| o == output) {
        state.display_leaving(output);
    }
    outputs_off(&mut state.backend_data).remove(&output.name());
    let orphan = output.user_data().get::<crate::shell::FullscreenSurface>().and_then(crate::shell::FullscreenSurface::clear);
    unmap_display(state, output);
    // The last display can leave a fullscreen window with no destination.
    if let Some(window) = orphan.filter(|w| w.alive()) {
        state.leave_fullscreen(&window);
    }
    state.move_auto_layers(std::slice::from_ref(output));
}

fn unmap_display<B: Backend + 'static>(state: &mut AnvilState<B>, output: &Output) {
    state.retire_display_captures(output);
    state.space.unmap_output(output);
    state.mirrors.retain(|m| m != output);
    state.displays_off.retain(|o| o != output);
    state.lid_hidden.retain(|o| o != output);
    state.remote_desktop.forget(output);
    crate::render::set_mirror_source(output, None);
    state.space.refresh();
}

/// A mirror serves its own captures. At zero brightness the source panel
/// still owns the desktop, but only the mirror can serve its requests.
fn capture_outputs<'a>(screen: &'a Output, scene: &'a Output, outputs_off: &std::collections::HashSet<String>) -> impl Iterator<Item = &'a Output> {
    let dark_source = (scene != screen && outputs_off.contains(&scene.name())).then_some(scene);
    std::iter::once(screen).chain(dark_source)
}

/// A mirror takes shots at its own size and rotation. Its source
/// supplies the scene, including the lock screen.
fn display_shots(
    ipc: &mut crate::ipc::IpcState,
    screen: &Output,
    scene: &Output,
    outputs_off: &std::collections::HashSet<String>,
    mut take: impl FnMut(&mut crate::ipc::IpcState, crate::screenshot::Shot, &Output, &Output),
) -> usize {
    if ipc.pending_screenshots.is_empty() {
        return 0;
    }
    let mut count = 0;
    for target in capture_outputs(screen, scene, outputs_off) {
        for shot in ipc.shots_for(target) {
            take(ipc, shot, target, scene);
            count += 1;
        }
    }
    count
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::{ConnectorAction, ConnectorChange};

    #[test]
    fn a_touchpad_tap_cannot_inflate_motion_latency() {
        use crate::input_thread::{Button, Ev, Motion, test_device};
        use smithay::backend::input::{DeviceCapability, InputEvent};

        let mut pad = test_device(1, "Touchpad", DeviceCapability::Pointer);
        std::sync::Arc::get_mut(&mut pad.0).unwrap().tap_fingers = 3;
        let mut track = crate::touch_health::Track::default();
        let now = crate::contacts::now_us();
        // A tap can arrive on lift with the time of the first contact.
        let down = now - 96_000;
        for (time, pressed) in [(down, true), (now, false)] {
            let event = Ev { time, device: pad.clone(), data: Button { code: 0x110, pressed } };
            super::note_thread_touch(&mut track, &InputEvent::PointerButton { event });
        }
        assert_eq!(track.health(crate::contacts::now_us()).reports_minute, 0);
        // The same timestamp on motion is evidence of a real delay.
        let event = Ev { time: down, device: pad, data: Motion { dx: 1., dy: 0., ux: 1., uy: 0. } };
        super::note_thread_touch(&mut track, &InputEvent::PointerMotion { event });
        let touch = track.health(crate::contacts::now_us());
        assert_eq!(touch.reports_minute, 1);
        assert!(touch.latency_max_us >= 96_000);
    }

    mod cursor_client {
        use crate::test_panels::{Rig, TestBackend, isolated, ready};
        use std::os::{fd::AsRawFd, unix::net::UnixStream};
        use wayland_client::{
            Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
            protocol::{wl_callback, wl_compositor::WlCompositor, wl_output::WlOutput, wl_pointer::WlPointer, wl_registry, wl_seat::WlSeat, wl_surface::WlSurface},
        };
        use wayland_protocols::{
            ext::{
                image_capture_source::v1::client::{
                    ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source, ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 as Sources,
                },
                image_copy_capture::v1::client::{
                    ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1 as Cursor,
                    ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1 as Frame,
                    ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1 as Copier, Options},
                    ext_image_copy_capture_session_v1::{Event, ExtImageCopyCaptureSessionV1 as Session},
                },
            },
            wp::cursor_shape::v1::client::{
                wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1 as Device},
                wp_cursor_shape_manager_v1::WpCursorShapeManagerV1 as Shapes,
            },
        };

        #[derive(Default)]
        struct Client {
            compositor: Option<WlCompositor>,
            seat: Option<WlSeat>,
            shapes: Option<Shapes>,
            output: Option<WlOutput>,
            sources: Option<Sources>,
            copier: Option<Copier>,
            stopped: usize,
            synced: bool,
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for Client {
            fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
                let wl_registry::Event::Global { name, interface, .. } = event else { return };
                match interface.as_str() {
                    "wl_compositor" => c.compositor = Some(registry.bind(name, 1, qh, ())),
                    "wl_seat" => c.seat = Some(registry.bind(name, 5, qh, ())),
                    "wp_cursor_shape_manager_v1" => c.shapes = Some(registry.bind(name, 1, qh, ())),
                    "wl_output" => c.output = Some(registry.bind(name, 1, qh, ())),
                    "ext_output_image_capture_source_manager_v1" => c.sources = Some(registry.bind(name, 1, qh, ())),
                    "ext_image_copy_capture_manager_v1" => c.copier = Some(registry.bind(name, 1, qh, ())),
                    _ => {}
                }
            }
        }
        delegate_noop!(Client: ignore WlCompositor);
        delegate_noop!(Client: ignore WlSurface);
        delegate_noop!(Client: ignore WlSeat);
        delegate_noop!(Client: ignore WlPointer);
        delegate_noop!(Client: ignore WlOutput);
        delegate_noop!(Client: ignore Shapes);
        delegate_noop!(Client: ignore Device);
        delegate_noop!(Client: ignore Sources);
        delegate_noop!(Client: ignore Source);
        delegate_noop!(Client: ignore Copier);
        delegate_noop!(Client: ignore Cursor);
        delegate_noop!(Client: ignore Frame);
        impl Dispatch<Session, ()> for Client {
            fn event(c: &mut Self, _: &Session, event: Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                if matches!(event, Event::Stopped) {
                    c.stopped += 1;
                }
            }
        }
        impl Dispatch<wl_callback::WlCallback, ()> for Client {
            fn event(c: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                c.synced = true;
            }
        }
        struct Viewer {
            server: smithay::reexports::wayland_server::Client,
            conn: Connection,
            queue: EventQueue<Client>,
            client: Client,
        }
        impl Viewer {
            fn connect(rig: &mut Rig) -> Self {
                let (server, peer) = UnixStream::pair().unwrap();
                let server = rig.state.display_handle.insert_client(server, std::sync::Arc::new(crate::state::ClientState::default())).unwrap();
                let conn = Connection::from_socket(peer).unwrap();
                let queue = conn.new_event_queue();
                conn.display().get_registry(&queue.handle(), ());
                let mut viewer = Self { server, conn, queue, client: Client::default() };
                viewer.sync(rig);
                viewer
            }
            fn sync(&mut self, rig: &mut Rig) {
                self.client.synced = false;
                self.conn.display().sync(&self.queue.handle(), ());
                rig.until("the cursor client lost its connection", |_| {
                    self.queue.flush().unwrap();
                    if let Some(guard) = self.queue.prepare_read()
                        && ready(guard.connection_fd().as_raw_fd(), 0)
                    {
                        guard.read().unwrap();
                    }
                    self.queue.dispatch_pending(&mut self.client).unwrap();
                    self.client.synced
                });
            }
        }

        fn shape_after_unplug(had_pointer: bool) {
            let mut rig = Rig::start();
            if !had_pointer {
                rig.state.seat.remove_pointer();
            }
            let mut viewer = Viewer::connect(&mut rig);
            let qh = viewer.queue.handle();
            let pointer = viewer.client.seat.as_ref().unwrap().get_pointer(&qh, ());
            viewer.sync(&mut rig);
            if had_pointer {
                rig.state.seat.remove_pointer();
            }
            let device = viewer.client.shapes.as_ref().unwrap().get_pointer(&pointer, &qh, ());
            device.set_shape(1, Shape::Default);
            device.destroy();
            pointer.release();
            viewer.sync(&mut rig);
        }

        #[test]
        fn a_pointerless_seat_gives_an_inert_shape_device() {
            isolated("udev::tests::cursor_client::a_pointerless_seat_gives_an_inert_shape_device", || shape_after_unplug(false));
        }

        #[test]
        fn a_removed_pointer_gives_an_inert_shape_device() {
            isolated("udev::tests::cursor_client::a_removed_pointer_gives_an_inert_shape_device", || shape_after_unplug(true));
        }

        #[test]
        fn a_shape_device_outlives_its_binding_but_not_the_seats_pointer() {
            use smithay::{
                backend::input::InputTime,
                input::pointer::{CursorIcon, CursorImageStatus, MotionEvent},
                reexports::wayland_server::protocol::wl_surface::WlSurface as Surface,
            };
            use wayland_client::Proxy;

            isolated("udev::tests::cursor_client::a_shape_device_outlives_its_binding_but_not_the_seats_pointer", || {
                let mut rig = Rig::start();
                let mut viewer = Viewer::connect(&mut rig);
                let qh = viewer.queue.handle();
                let seat = viewer.client.seat.clone().unwrap();
                let shapes = viewer.client.shapes.clone().unwrap();
                let surface = viewer.client.compositor.as_ref().unwrap().create_surface(&qh, ());
                let pointer = seat.get_pointer(&qh, ());
                let device = shapes.get_pointer(&pointer, &qh, ());
                pointer.release();
                let _next = seat.get_pointer(&qh, ());
                viewer.sync(&mut rig);
                let window: Surface = viewer.server.object_from_protocol_id(&rig.state.display_handle, surface.id().protocol_id()).unwrap();
                let enter = |rig: &mut Rig, serial: u32| {
                    let event = MotionEvent { location: (1.0, 1.0).into(), serial: serial.into(), time: InputTime::now() };
                    rig.state.pointer.clone().motion(&mut rig.state, Some((window.clone().into(), (0.0, 0.0).into())), &event);
                };
                enter(&mut rig, 17);
                device.set_shape(17, Shape::Text);
                viewer.sync(&mut rig);
                assert!(matches!(rig.state.cursor_status, CursorImageStatus::Named(CursorIcon::Text)));

                rig.state.seat.remove_pointer();
                rig.state.pointer = rig.state.seat.add_pointer();
                let fresh = shapes.get_pointer(&seat.get_pointer(&qh, ()), &qh, ());
                viewer.sync(&mut rig);
                enter(&mut rig, 18);
                fresh.set_shape(18, Shape::Pointer);
                device.set_shape(18, Shape::Text);
                viewer.sync(&mut rig);
                assert!(matches!(rig.state.cursor_status, CursorImageStatus::Named(CursorIcon::Pointer)));
            });
        }

        fn rejected_share(cursor: bool) {
            let mut rig = Rig::start();
            let mut viewer = Viewer::connect(&mut rig);
            let qh = viewer.queue.handle();
            // Bind an extra output and lose it between making the source and asking to share it.
            let output = smithay::output::Output::new("DP-1".into(), rig.panels[0].physical_properties());
            let mode = rig.panels[0].current_mode().unwrap();
            output.change_current_state(Some(mode), None, None, None);
            output.set_preferred(mode);
            let global = output.create_global::<crate::state::AnvilState<TestBackend>>(&rig.state.display_handle);
            viewer.sync(&mut rig);
            let source = viewer.client.sources.as_ref().unwrap().create_source(viewer.client.output.as_ref().unwrap(), &qh, ());
            viewer.sync(&mut rig);
            rig.state.display_handle.remove_global::<crate::state::AnvilState<TestBackend>>(global);
            let removed = output.downgrade();
            drop(output);
            assert!(removed.upgrade().is_none());
            let copier = viewer.client.copier.as_ref().unwrap();
            let share = if cursor {
                let pointer = viewer.client.seat.as_ref().unwrap().get_pointer(&qh, ());
                let cursor = copier.create_pointer_cursor_session(&source, &pointer, &qh, ());
                let share = cursor.get_capture_session(&qh, ());
                cursor.destroy();
                share
            } else {
                copier.create_session(&source, Options::empty(), &qh, ())
            };
            // Both requests are in flight before the client can hear stopped.
            share.create_frame(&qh, ()).destroy();
            share.create_frame(&qh, ()).destroy();
            viewer.sync(&mut rig);
            assert_eq!(viewer.client.stopped, 1);
            share.destroy();
            viewer.sync(&mut rig);
            assert!(rig.state.image_copy_capture_state.sessions().is_empty());
            assert!(rig.state.image_copy_capture_state.cursor_sessions().is_empty());
        }

        #[test]
        fn a_rejected_cursor_share_releases_each_destroyed_frame() {
            isolated("udev::tests::cursor_client::a_rejected_cursor_share_releases_each_destroyed_frame", || rejected_share(true));
        }

        #[test]
        fn a_rejected_output_share_releases_each_destroyed_frame() {
            isolated("udev::tests::cursor_client::a_rejected_output_share_releases_each_destroyed_frame", || rejected_share(false));
        }
    }

    mod mirror {
        use super::super::{Fourcc, FrameFlags, GlesRenderer, MemoryRenderBuffer, WlMode, drm_frame_flags, mirror_mode_change};
        use crate::render::{Fit, FrameElements, OutputRenderElements};
        use crate::test_panels::{Rig, isolated};
        use smithay::{
            backend::{
                egl::{EGLContext, EGLDevice, EGLDisplay},
                renderer::{
                    damage::OutputDamageTracker,
                    element::{Element, Kind, Wrap, memory::MemoryRenderBufferRenderElement},
                },
            },
            output::{Output, OutputModeSource, Scale},
            utils::{Rectangle, Transform},
        };

        fn renderer() -> GlesRenderer {
            let device = EGLDevice::enumerate().unwrap().find(EGLDevice::is_software).unwrap();
            // SAFETY: the display owns the device and this thread owns the context.
            let display = unsafe { EGLDisplay::new(device) }.unwrap();
            unsafe { GlesRenderer::new(EGLContext::new(&display).unwrap()) }.unwrap()
        }

        #[test]
        #[ignore = "live: a private desktop with a software EGL device"]
        fn a_drm_screenshot_waits_for_its_own_renderers_pixels() {
            use super::super::{ShotBatch, shot_fence};
            use crate::{
                screenshot,
                test_panels::{isolated_with_env, ready},
            };
            use olo_protocol::Reply;
            use smithay::backend::renderer::{
                Color32F,
                gles::GlesTexture,
                sync::{Fence, Interrupted, SyncPoint},
            };
            use std::{
                io::{BufRead, BufReader, Write},
                os::{
                    fd::{AsRawFd, OwnedFd},
                    unix::net::UnixStream,
                },
                time::Duration,
            };

            // Delay notification of a real software fence, as a DRM
            // render node does while the display thread carries on.
            #[derive(Debug)]
            struct Held(UnixStream, SyncPoint);
            impl Fence for Held {
                fn is_signaled(&self) -> bool {
                    ready(self.0.as_raw_fd(), 0) && self.1.is_reached()
                }
                fn wait(&self) -> Result<(), Interrupted> {
                    panic!("a screenshot must not wait on the display thread")
                }
                fn is_exportable(&self) -> bool {
                    true
                }
                fn export(&self) -> Option<OwnedFd> {
                    Some(self.0.try_clone().unwrap().into())
                }
            }

            let software = [("GALLIUM_DRIVER", "llvmpipe"), ("LP_NUM_THREADS", "2"), ("MESA_SHADER_CACHE_DISABLE", "true")];
            isolated_with_env("udev::tests::mirror::a_drm_screenshot_waits_for_its_own_renderers_pixels", &software, || {
                let mut rig = Rig::start();
                let mut gpu = renderer();
                let panel = rig.panels[0].clone();
                configure(&panel, (64, 48), 1.0);
                let folder = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
                let start = |rig: &Rig, gpu: &mut GlesRenderer, name: &str, clear| {
                    let (conn, peer) = crate::ipc::Conn::test_pair();
                    let mut shot = screenshot::Shot::screen(folder.join(name));
                    shot.conn = Some(conn);
                    let pending = screenshot::start::<_, GlesTexture>(shot, gpu, &panel, &rig.state.space, Vec::new(), None, clear, false, ((0., 0.).into(), None));
                    (pending, peer)
                };
                let answer = |rig: &mut Rig, peer: UnixStream| {
                    rig.until("the screenshot never answered", |_| ready(peer.as_raw_fd(), 0));
                    let mut line = String::new();
                    BufReader::new(peer).read_line(&mut line).unwrap();
                    serde_json::from_str::<Reply>(&line).unwrap()
                };
                let red = Color32F::new(1., 0., 0., 1.);
                let blue = Color32F::new(0., 0., 1., 1.);
                let (first, one) = start(&rig, &mut gpu, "one.png", red);
                let (second, two) = start(&rig, &mut gpu, "two.png", blue);
                let (gate, mut signal) = UnixStream::pair().unwrap();
                let sync = Held(gate, shot_fence(&mut gpu).expect("software EGL fence"));
                let batch = ShotBatch::new(&rig.state.handle, &gpu, vec![first, second], sync.into());
                rig.step();
                assert!(!batch.ready() && !ready(one.as_raw_fd(), 0) && !ready(two.as_raw_fd(), 0));
                assert!(batch.timeout(Duration::from_secs(1)) > Duration::from_millis(16));
                signal.write_all(&[1]).unwrap();
                assert!(!batch.ready(), "a pollable fence waits for the event loop");
                rig.until("the screenshot fence never woke the loop", |_| batch.ready());
                batch.finish(&rig.state.handle, &mut rig.state.ipc, Some(&mut gpu));
                for (name, peer, pixel) in [("one.png", one, [255, 0, 0, 255]), ("two.png", two, [0, 0, 255, 255])] {
                    assert_eq!(answer(&mut rig, peer), Reply::Ok);
                    let pixels = image::open(folder.join(name)).unwrap().to_rgba8();
                    assert_eq!(pixels.dimensions(), (64, 48));
                    assert_eq!(pixels.get_pixel(32, 24).0, pixel);
                }

                // On a headless display the second client's picture must
                // arrive even if the first notification never comes.
                let mut readbacks = crate::headless::Readbacks::default();
                let (slow, waiting) = start(&rig, &mut gpu, "held.png", red);
                let (gate, mut release) = UnixStream::pair().unwrap();
                readbacks.submit(&rig.state.handle, &mut gpu, &mut rig.state.ipc, vec![slow], |r| Some(Held(gate, shot_fence(r).unwrap()).into()));
                let (fast, later) = start(&rig, &mut gpu, "ready.png", blue);
                readbacks.submit(&rig.state.handle, &mut gpu, &mut rig.state.ipc, vec![fast], shot_fence);
                rig.until("the later screenshot waited for the first notification", |rig| {
                    readbacks.finish(&rig.state.handle, &mut gpu, &mut rig.state.ipc);
                    ready(later.as_raw_fd(), 0)
                });
                assert_eq!(answer(&mut rig, later), Reply::Ok);
                assert_eq!(image::open(folder.join("ready.png")).unwrap().to_rgba8().get_pixel(32, 24).0, [0, 0, 255, 255]);
                assert!(!ready(waiting.as_raw_fd(), 0));
                release.write_all(&[1]).unwrap();
                rig.until("the delayed screenshot never answered", |rig| readbacks.finish(&rig.state.handle, &mut gpu, &mut rig.state.ipc));
                assert_eq!(answer(&mut rig, waiting), Reply::Ok);
                assert_eq!(image::open(folder.join("held.png")).unwrap().to_rgba8().get_pixel(32, 24).0, [255, 0, 0, 255]);

                // A software renderer can finish before the loop asks
                // for a fence. The picture needs neither a timer nor a repaint.
                let (done, peer) = start(&rig, &mut gpu, "done.png", red);
                let copied = shot_fence(&mut gpu).unwrap();
                rig.until("the software copy never finished", |_| copied.is_reached());
                readbacks.submit(&rig.state.handle, &mut gpu, &mut rig.state.ipc, vec![done], |_| Some(SyncPoint::signaled()));
                let idle = Duration::from_secs(1);
                assert_eq!(readbacks.timeout(idle), idle, "a completed copy scheduled another wake");
                assert_eq!(answer(&mut rig, peer), Reply::Ok);

                let (lost, peer) = start(&rig, &mut gpu, "gone.png", red);
                let (gate, signal) = UnixStream::pair().unwrap();
                let sync = Held(gate, shot_fence(&mut gpu).unwrap());
                ShotBatch::new(&rig.state.handle, &gpu, vec![lost], sync.into()).failed(&rig.state.handle, &mut rig.state.ipc, "GPU removed");
                assert!(matches!(answer(&mut rig, peer), Reply::Error { .. }));
                assert!(ready(signal.as_raw_fd(), 0), "the removed GPU left a fence watch");
                assert!(!folder.join("gone.png").exists());

                let (old, peer) = start(&rig, &mut gpu, "replaced.png", blue);
                let fence = shot_fence(&mut gpu).unwrap();
                let batch = ShotBatch::new(&rig.state.handle, &gpu, vec![old], fence);
                rig.until("the last software fence never finished", |_| batch.ready());
                crate::render::let_go_of_kept_target();
                let mut replacement = renderer();
                batch.finish(&rig.state.handle, &mut rig.state.ipc, Some(&mut replacement));
                assert!(matches!(answer(&mut rig, peer), Reply::Error { .. }));
                assert!(!folder.join("replaced.png").exists());
            });
        }

        fn configure(output: &Output, size: (i32, i32), scale: f64) {
            output.change_current_state(Some(WlMode { size: size.into(), refresh: 60_000 }), Some(Transform::Normal), Some(Scale::Fractional(scale)), None);
        }

        type ElementOnScreen = FrameElements<GlesRenderer, MemoryRenderBufferRenderElement<GlesRenderer>>;

        fn frame(renderer: &mut GlesRenderer, fit: Fit, buffer: &MemoryRenderBuffer, y: f64, kind: Kind) -> Vec<ElementOnScreen> {
            let element = MemoryRenderBufferRenderElement::from_buffer(renderer, (490.0, y), buffer, None, None, None, kind).unwrap();
            crate::render::frame(vec![OutputRenderElements::Window(Wrap::from(element))], Some(fit))
        }

        #[test]
        #[ignore = "live: software EGL and the DRM mirror damage tracker"]
        fn a_drm_mirror_keeps_damage_at_the_source_scale() {
            isolated("udev::tests::mirror::a_drm_mirror_keeps_damage_at_the_source_scale", || {
                let rig = Rig::start();
                let [source, mirror] = &rig.panels;
                configure(source, (1920, 1080), 1.0);
                configure(mirror, (1920, 1200), 1.5);
                let fit = crate::render::fit_outputs(mirror, source, &rig.state.space);
                assert_eq!(fit.offset, (0, 60).into());
                let mut renderer = renderer();
                let mut last = None;
                let source_scale = Some(source.current_scale().fractional_scale().into());
                let mode = mirror_mode_change(mirror, &mut last, source_scale).unwrap();
                let mut tracker = OutputDamageTracker::from_mode_source(mode.clone());
                let strip = Rectangle::new((0, 90).into(), (80, 4).into());
                let mut buffer = MemoryRenderBuffer::new(Fourcc::Argb8888, (80, 120), 1, Transform::Normal, Some(vec![strip]));
                let first = frame(&mut renderer, fit, &buffer, 960.0, Kind::Unspecified);
                assert!(tracker.damage_output(1, &first).unwrap().0.is_some());
                assert!(tracker.damage_output(1, &first).unwrap().0.is_none());
                buffer
                    .render()
                    .draw(|bytes| {
                        bytes[90 * 80 * 4..94 * 80 * 4].fill(255);
                        Ok::<_, ()>(vec![strip])
                    })
                    .unwrap();
                let next = frame(&mut renderer, fit, &buffer, 960.0, Kind::Unspecified);
                let changed = tracker.damage_output(1, &next).unwrap().0;
                assert_eq!(changed, Some(&vec![Rectangle::new((490, 1110).into(), (80, 4).into())]));
                let (_, scale, _) = <(_, _, _)>::try_from(mode).unwrap();
                assert_eq!(next[0].geometry(scale), Rectangle::new((490, 1020).into(), (80, 120).into()));
                assert_eq!(&*next[0].opaque_regions(scale), &[Rectangle::new((0, 90).into(), (80, 4).into())]);
                assert_eq!(mirror_mode_change(mirror, &mut last, source_scale), None);
                mirror.change_current_state(None, Some(Transform::_90), None, None);
                let turned = mirror_mode_change(mirror, &mut last, source_scale);
                assert_eq!(turned, Some(OutputModeSource::Static { size: (1920, 1200).into(), scale, transform: Transform::_90 }));
                assert_eq!(mirror_mode_change(mirror, &mut last, None), Some(OutputModeSource::from(mirror)));
                assert_eq!(mirror_mode_change(mirror, &mut last, None), None);
            });
        }

        #[test]
        #[ignore = "live: software EGL and opposite crops of the same cursor"]
        fn a_drm_mirror_composes_only_the_clipped_cursor() {
            isolated("udev::tests::mirror::a_drm_mirror_composes_only_the_clipped_cursor", || {
                let rig = Rig::start();
                let [source, mirror] = &rig.panels;
                configure(source, (1280, 800), 1.0);
                configure(mirror, (1280, 1280), 1.0);
                let fit = crate::render::fit_outputs(mirror, source, &rig.state.space);
                let mut renderer = renderer();
                let buffer = MemoryRenderBuffer::new(Fourcc::Argb8888, (22, 22), 1, Transform::Normal, None);
                // A crosshair with its hotspot ten pixels down, at y=5 and y=793.
                let [top, middle, bottom] = [5.0, 400.0, 793.0].map(|y| frame(&mut renderer, fit, &buffer, y - 10.0, Kind::Cursor));
                assert_eq!(top[0].id(), bottom[0].id());
                assert_eq!(top[0].current_commit(), bottom[0].current_commit());
                assert_eq!(top[0].src(), Rectangle::new((0.0, 5.0).into(), (22.0, 17.0).into()));
                assert_eq!(bottom[0].src(), Rectangle::new((0.0, 0.0).into(), (22.0, 17.0).into()));
                let plane = |elements: &[ElementOnScreen]| elements[0].kind() == Kind::Cursor && drm_frame_flags(Some(fit), elements).contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
                assert_eq!([plane(&top), plane(&middle), plane(&bottom)], [false, true, false]);
            });
        }
    }

    #[test]
    fn a_connector_with_unknown_state_starts_a_new_wait_when_it_returns() {
        use super::connector::State::{Connected, Unknown};
        use std::time::Instant;
        let [panel, dock] = [1, 2].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
        let start = Instant::now();
        let next = start + super::IDENTIFY_WAIT;
        let mut waits = std::collections::HashMap::from([(panel, start), (dock, start)]);
        super::retain_connected_waits(&mut waits, |handle| Some(if *handle == dock { Unknown } else { Connected }));
        assert_eq!(waits.get(&panel), Some(&start));
        assert_eq!(*waits.entry(dock).or_insert(next), next);
        super::retain_connected_waits(&mut waits, |_| Some(Connected));
        assert_eq!(waits.get(&dock), Some(&next));
    }

    #[test]
    fn an_edid_retry_belongs_to_one_wait_and_crtc() {
        use std::time::{Duration, Instant};
        let [first, next] = [1, 2].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
        let start = Instant::now();
        let reconnect = start + Duration::from_millis(1);
        assert!(!super::current_wait(None, start, true, Some(first), first));
        assert!(!super::current_wait(Some(&reconnect), start, true, Some(next), first));
        assert!(!super::current_wait(Some(&reconnect), start, true, Some(first), first));
        assert!(!super::current_wait(Some(&start), start, true, Some(next), first));
        assert!(!super::current_wait(Some(&start), start, true, None, first));
        assert!(!super::current_wait(Some(&start), start, false, Some(first), first));
        assert!(super::current_wait(Some(&reconnect), reconnect, true, Some(next), next));
    }

    #[test]
    fn a_failed_edid_probe_retries_in_the_same_wait() {
        use super::{Duration, Instant, TimeoutAction};
        let handle = smithay::reexports::drm::control::from_u32(1).unwrap();
        let crtc = smithay::reexports::drm::control::from_u32(2).unwrap();
        let since = Instant::now();
        let mut waits = super::HashMap::from([(handle, since)]);
        let mut setup = super::OutputSetup::default();
        let interval = Duration::from_millis(100);
        let last = Duration::from_millis(1);
        for (elapsed, expected) in [(interval, interval), (super::IDENTIFY_WAIT - last, last)] {
            let next = setup.probe_failed(&mut waits, handle, elapsed);
            assert!(matches!(next, TimeoutAction::ToDuration(delay) if delay == expected));
            assert!(super::current_wait(waits.get(&handle), since, true, Some(crtc), crtc));
            assert!(!setup.retry_on_mode_change(handle, &test_modes()));
        }
    }

    #[test]
    fn failed_edid_probes_stop_at_the_deadline_and_retry_on_a_mode_change() {
        use super::{Instant, TimeoutAction};
        let handle = smithay::reexports::drm::control::from_u32(1).unwrap();
        let crtc = smithay::reexports::drm::control::from_u32(2).unwrap();
        let mut waits = super::HashMap::from([(handle, Instant::now())]);
        let mut setup = super::OutputSetup::default();
        assert!(matches!(setup.probe_failed(&mut waits, handle, super::IDENTIFY_WAIT), TimeoutAction::Drop));
        assert!(waits.is_empty());
        assert_eq!(setup.scan_action(ConnectorChange::ModesChanged, handle, Some(crtc), &[]), None);
        assert_eq!(setup.scan_action(ConnectorChange::ModesChanged, handle, Some(crtc), &test_modes()), Some(ConnectorAction::Connect(crtc)));
        setup.scan_action(ConnectorChange::Disconnected, handle, None, &[]);
        assert!(!setup.retry_on_mode_change(handle, &test_modes()));
    }

    #[test]
    fn a_drm_mirror_takes_its_own_shot_of_the_source() {
        use crate::test_panels::{Rig, isolated};

        isolated("udev::tests::a_drm_mirror_takes_its_own_shot_of_the_source", || {
            let mut rig = Rig::start();
            let [source, mirror] = &rig.panels;
            rig.state.space.unmap_output(mirror);
            let mode = super::WlMode { size: (1280, 800).into(), refresh: 60_000 };
            mirror.change_current_state(Some(mode), Some(smithay::utils::Transform::_90), None, None);
            rig.state.mirrors.push(mirror.clone());
            crate::render::set_mirror_source(mirror, Some(source.clone()));
            for output in [source, mirror] {
                let mut shot = crate::screenshot::Shot::screen(std::env::temp_dir().join(output.name()));
                shot.output = Some(output.name());
                rig.state.request_screenshot(shot).unwrap();
            }
            let scene = crate::render::mirror_source(mirror).unwrap();
            assert!(super::capture_outputs(mirror, &scene, &rig.state.backend_data.off).eq([mirror]));
            assert!(super::capture_outputs(source, source, &rig.state.backend_data.off).eq([source]));
            let count = super::display_shots(&mut rig.state.ipc, mirror, &scene, &rig.state.backend_data.off, |_, shot, target, scene| {
                assert_eq!(shot.output, Some(mirror.name()));
                assert_eq!(crate::capture::size(target), Some((800, 1280).into()), "the screenshot uses the rotated mirror's mode");
                assert_eq!(target, mirror);
                assert_eq!(scene, source, "the lock overlays come from the source");
                assert_eq!(crate::render::mirror_source(target).as_ref(), Some(scene));
            });
            assert_eq!(count, 1);
            assert_eq!(rig.state.ipc.shots_for(source).len(), 1);
            assert!(rig.state.ipc.pending_screenshots.is_empty());

            let mut shot = crate::screenshot::Shot::screen(std::env::temp_dir().join(mirror.name()));
            shot.output = Some(mirror.name());
            rig.state.request_screenshot(shot).unwrap();
            super::unmap_display(&mut rig.state, mirror);
            assert!(rig.state.ipc.pending_screenshots.is_empty());
            assert!(!rig.state.mirrors.contains(mirror));
            assert!(crate::render::mirror_source(mirror).is_none());
        });
    }

    #[test]
    fn a_replacement_display_cannot_finish_a_click_sent_to_its_predecessor() {
        use crate::input_handler::touch_input_tests::Window;
        use crate::test_panels::{HEIGHT, Rig, WIDTH, isolated};
        use olo_protocol::{Reply, Request, SyntheticEvent as S};

        isolated("udev::tests::a_replacement_display_cannot_finish_a_click_sent_to_its_predecessor", || {
            let mut rig = Rig::start();
            let mut app = Window::framed(&mut rig, 1);
            let old = rig.panels[1].clone();
            assert!(rig.state.synthetic_input(S::Move { x: f64::from(WIDTH + WIDTH / 2), y: f64::from(HEIGHT / 2) }));
            for pressed in [true, false] {
                assert!(rig.state.synthetic_input(S::Button { button: 0x110, pressed }));
            }
            app.title(&mut rig, "Frame submitted");
            rig.state.space.refresh();
            crate::state::felt_framed(&mut rig.state.felt, &rig.state.space, &old);
            assert!(rig.state.felt.awaits_show());

            rig.detach(&old.name());
            let new = rig.attach_as(&old.name(), WIDTH, HEIGHT, ("Other", "Monitor", "2"));
            assert_ne!(old, new);
            let state = &mut rig.state;
            let arrived = super::frame_arrived(&state.space, &state.mirrors, &state.remote_desktop.hidden, &mut state.felt, |o| o == &new);
            assert_eq!(arrived.unwrap().0, new);
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            let Some(Reply::Timings { timings }) = state.handle_ipc(Request::Timings { quiet: true }, &conn) else { panic!("missing timings") };
            assert!(timings.felt.is_empty(), "the disconnected display never presented the frame");
        });
    }

    #[test]
    fn a_flip_still_completes_after_the_display_becomes_a_mirror() {
        use crate::input_handler::touch_input_tests::Window;
        use crate::test_panels::{Rig, isolated};

        isolated("udev::tests::a_flip_still_completes_after_the_display_becomes_a_mirror", || {
            let mut rig = Rig::start();
            let _app = Window::framed(&mut rig, 1);
            let client = rig.state.all_windows()[0].meta().owner.borrow().as_ref().unwrap().1.clone();
            let state = &mut rig.state;
            let [source, mirror] = &rig.panels;
            // Publish the window's new output after the fixture moved it.
            state.space.refresh();
            let now = std::time::Instant::now();
            state.felt.pressed(crate::felt::What::Key, client.clone(), || "test".into(), None, now);
            state.felt.drew(&client, now);
            crate::state::felt_framed(&mut state.felt, &state.space, mirror);
            assert!(state.felt.awaits_show());

            state.space.unmap_output(mirror);
            state.mirrors.push(mirror.clone());
            crate::render::set_mirror_source(mirror, Some(source.clone()));
            let arrived = super::frame_arrived(&state.space, &state.mirrors, &state.remote_desktop.hidden, &mut state.felt, |o| o == mirror);
            assert_eq!(state.felt.kept().count(), 1, "the key is still waiting for the frame that showed it");
            assert_eq!(arrived.unwrap().0, *mirror);
        });
    }

    #[test]
    fn a_lit_mirror_takes_its_dark_sources_shots_too() {
        use crate::input_handler::touch_input_tests::Window;
        use crate::test_panels::{Rig, isolated};

        isolated("udev::tests::a_lit_mirror_takes_its_dark_sources_shots_too", || {
            let mut rig = Rig::start();
            let _app = Window::framed(&mut rig, 0);
            let window = rig.state.all_windows().pop().unwrap();
            let [source, mirror] = &rig.panels;
            rig.state.space.unmap_output(mirror);
            let mode = super::WlMode { size: (1280, 800).into(), refresh: 60_000 };
            mirror.change_current_state(Some(mode), None, None, None);
            rig.state.mirrors.push(mirror.clone());
            crate::render::set_mirror_source(mirror, Some(source.clone()));
            rig.state.warp_pointer((100.0, 100.0).into());
            // Brightness zero keeps the desktop on the panel.
            assert!(rig.state.set_output_on(source, false));
            assert!(rig.state.backend_data.off.contains(&source.name()));
            assert!(super::capture_outputs(mirror, source, &rig.state.backend_data.off).eq([mirror, source]));
            assert!(rig.state.displays_off.is_empty());
            for (output, window) in [(Some(source.name()), None), (Some(mirror.name()), None), (None, None), (None, Some(window.id()))] {
                let mut shot = crate::screenshot::Shot::screen(std::env::temp_dir().join("screen.png"));
                shot.output = output;
                shot.window = window;
                rig.state.request_screenshot(shot).unwrap();
            }

            let mut sizes = Vec::new();
            let count = super::display_shots(&mut rig.state.ipc, mirror, source, &rig.state.backend_data.off, |_, shot, target, scene| {
                assert_eq!(shot.output, Some(target.name()));
                assert_eq!(scene, source);
                let size = crate::capture::size(target).unwrap();
                sizes.push((size.w, size.h));
            });
            assert_eq!(count, 4, "the dark panel cannot draw its own frame");
            sizes.sort_unstable();
            assert_eq!(sizes, [(640, 480), (640, 480), (640, 480), (1280, 800)]);
            assert!(rig.state.ipc.pending_screenshots.is_empty());

            // With the last mirror dark, no frame can serve either request.
            assert!(rig.state.set_output_on(mirror, false));
            for output in [source, mirror] {
                let mut shot = crate::screenshot::Shot::screen(std::env::temp_dir().join("dark.png"));
                shot.output = Some(output.name());
                assert!(rig.state.request_screenshot(shot).is_err());
            }
            assert!(rig.state.ipc.pending_screenshots.is_empty());
        });
    }

    #[test]
    fn removing_a_card_after_losing_its_crtc_moves_windows_and_layers() {
        use crate::input_handler::touch_input_tests::{KeyboardLayer, Window};
        use crate::shell::{FullscreenSurface, shown_fullscreen};
        use crate::test_panels::{Rig, isolated, ready};
        use smithay::desktop::layer_map_for_output;
        use std::{io::BufRead, os::fd::AsRawFd};

        isolated("udev::tests::removing_a_card_after_losing_its_crtc_moves_windows_and_layers", || {
            let mut rig = Rig::start();
            let mut app = Window::framed(&mut rig, 0);
            let window = rig.state.all_windows().pop().unwrap();
            app.go_fullscreen(&mut rig);
            let _layer = KeyboardLayer::open(&mut rig, "test-bar");
            rig.state.space.refresh();
            let [gone, kept] = &rig.panels;
            let bar = |output| layer_map_for_output(output).layers().any(|layer| layer.namespace() == "test-bar");
            assert!(shown_fullscreen(&rig.state.space, gone).as_ref() == Some(&window));
            assert!(bar(gone) && !bar(kept));
            let (conn, peer) = crate::ipc::Conn::test_pair();
            let mut shot = crate::screenshot::Shot::screen(std::env::temp_dir().join("screen.png"));
            shot.output = Some(gone.name());
            shot.conn = Some(conn);
            rig.state.request_screenshot(shot).unwrap();

            // The scanner lost the mapping. Only the card's surface remains.
            super::retire_display(&mut rig.state, gone, |data| &mut data.off);
            assert!(ready(peer.as_raw_fd(), 0), "no reply on card removal");
            let line = std::io::BufReader::new(peer).lines().next().unwrap().unwrap();
            assert!(matches!(serde_json::from_str(&line).unwrap(), olo_protocol::Reply::Error { message } if message.contains(&gone.name())));
            let moved = shown_fullscreen(&rig.state.space, kept).as_ref() == Some(&window);
            assert_eq!((moved, bar(kept), bar(gone)), (true, true, false), "the fullscreen window and the layer must move together");
            assert!(gone.user_data().get::<FullscreenSurface>().unwrap().get().is_none());
            assert!(rig.state.set_output_on(kept, false));
            super::retire_display(&mut rig.state, kept, |data| &mut data.off);
            assert!(!rig.state.backend_data.off.contains(&kept.name()));
            assert!(!window.meta().fullscreen.get(), "no display remains for the fullscreen window");
        });
    }

    #[test]
    fn a_drm_shot_ends_when_its_monitor_leaves() {
        use crate::test_panels::{Rig, isolated, ready};
        use std::{io::BufRead, os::fd::AsRawFd};

        isolated("udev::tests::a_drm_shot_ends_when_its_monitor_leaves", || {
            let mut rig = Rig::start();
            let monitor = rig.attach("DP-1");
            let (conn, peer) = crate::ipc::Conn::test_pair();
            for output in [&rig.panels[0], &monitor] {
                let mut shot = crate::screenshot::Shot::screen(std::env::temp_dir().join(output.name()));
                shot.output = Some(output.name());
                shot.conn = Some(conn.clone());
                rig.state.request_screenshot(shot).unwrap();
            }
            super::unmap_display(&mut rig.state, &monitor);
            assert!(ready(peer.as_raw_fd(), 0), "no reply on unplug");
            let line = std::io::BufReader::new(peer).lines().next().unwrap().unwrap();
            assert!(matches!(serde_json::from_str(&line).unwrap(), olo_protocol::Reply::Error { message } if message.contains("DP-1")));
            assert_eq!(rig.state.ipc.shots_for(&rig.panels[0]).len(), 1);
            rig.detach("DP-1");
            let replacement = rig.attach("DP-1");
            assert!(rig.state.ipc.shots_for(&replacement).is_empty());
        });
    }

    /// A display's mode is kept at a restart (`OLO_KEEP_MODES`) when the
    /// CRTC shows its timings, whatever the kernel's type bits and name
    /// say (a CRTC's mode and its connector's list differ in those).
    #[test]
    fn modes_kept_by_their_timings() {
        use smithay::reexports::drm::control::Mode;
        let raw = |clock: u32, name: &[u8], kind: u32| {
            let mut m: drm_ffi::drm_mode_modeinfo = unsafe { std::mem::zeroed() };
            (m.clock, m.hdisplay, m.hsync_start, m.hsync_end, m.htotal) = (clock, 5120, 5168, 5200, 5280);
            (m.vdisplay, m.vsync_start, m.vsync_end, m.vtotal, m.vrefresh) = (2880, 2883, 2888, 2962, 60);
            m.type_ = kind;
            for (k, b) in name.iter().enumerate() {
                m.name[k] = *b as _;
            }
            Mode::from(m)
        };
        let crtc = raw(938250, b"", 0);
        let listed = raw(938250, b"5120x2880", 0x48);
        assert!(crtc != listed, "the kernel's own equality tells them apart");
        assert!(smithay::backend::drm::same_timings(&crtc, &listed));
        assert!(!smithay::backend::drm::same_timings(&crtc, &raw(938000, b"5120x2880", 0x48)));
    }

    fn test_modes() -> [super::DrmMode; 2] {
        [(1280, 720, 1650, 750, 74250, 0), (1920, 1080, 2200, 1125, 148500, super::ModeTypeFlags::PREFERRED.bits())].map(test_mode)
    }

    fn test_mode((w, h, ht, vt, clock, kind): (u16, u16, u16, u16, u32, u32)) -> super::DrmMode {
        super::DrmMode::from(drm_ffi::drm_mode_modeinfo {
            clock,
            hdisplay: w,
            hsync_start: w + 8,
            hsync_end: w + 16,
            htotal: ht,
            hskew: 0,
            vdisplay: h,
            vsync_start: h + 3,
            vsync_end: h + 6,
            vtotal: vt,
            vscan: 0,
            vrefresh: 60,
            flags: 0,
            type_: kind,
            name: [0; 32],
        })
    }

    fn tiled_display() -> ([crate::tiles::Tile; 2], [super::DrmMode; 3]) {
        let tiles = ["1:1:2:1:0:0:2560:2880", "1:1:2:1:1:0:2560:2880"].map(|blob| crate::tiles::Tile::parse(blob.as_bytes()).unwrap());
        let modes = [(2560, 2880, 2720, 2960, 480_000, 0), (2560, 2880, 2720, 2960, 483_072, 0), (5120, 2880, 5280, 2962, 938_362, super::ModeTypeFlags::PREFERRED.bits())].map(test_mode);
        (tiles, modes)
    }

    #[test]
    fn drm_output_with_no_modes_stays_unmapped() {
        let physical =
            super::PhysicalProperties { size: (300, 200).into(), subpixel: smithay::output::Subpixel::Unknown, make: "Test".into(), model: "Monitor".into(), serial_number: "HDMI-A-1".into() };
        let config = olo_protocol::OutputConfig { mode: Some(olo_protocol::Mode { width: 1280, height: 720, refresh: 60_000 }), ..Default::default() };
        let mut setup = super::OutputSetup::default();
        let connector = smithay::reexports::drm::control::from_u32(1).unwrap();
        let mut probe = |modes: &[super::DrmMode]| super::prepare_output(&mut setup, connector, "HDMI-A-1".into(), physical.clone(), modes, Some(&config), None);
        assert!(probe(&[]).is_none());

        // When modes arrive, use the saved one and scale for the native one.
        let modes = test_modes();
        let (output, selected, native) = probe(&modes).unwrap();
        assert_eq!(selected, modes[0]);
        assert_eq!(output.current_mode(), Some(selected.into()));
        assert_eq!(native, modes[1].into());
        // The saved size still works after a dock changes the available rates.
        let faster = test_mode((1280, 720, 1650, 750, 92_813, 0));
        let nearer = test_mode((1280, 720, 1650, 750, 74_176, 0));
        let (output, selected, native) = probe(&[faster, modes[1], nearer]).unwrap();
        assert_eq!(selected, nearer);
        assert_eq!(output.current_mode(), Some(nearer.into()));
        assert_eq!(native, modes[1].into());
        // Without the saved size, start at the preferred mode.
        let (output, selected, _) = probe(&modes[1..]).unwrap();
        assert_eq!(selected, modes[1]);
        assert_eq!(output.current_mode(), Some(modes[1].into()));
    }

    #[test]
    fn a_late_native_mode_is_selectable_without_switching_the_display() {
        use crate::test_panels::{Rig, isolated};
        isolated("udev::tests::a_late_native_mode_is_selectable_without_switching_the_display", || {
            let mut rig = Rig::start();
            rig.state.backend_data.allow_resolution_change = true;
            let output = rig.attach_sized("DP-2", 1280, 720);
            let [active, fallback] = test_modes();
            let native = test_mode((3840, 2560, 4000, 2600, 624_000, super::ModeTypeFlags::PREFERRED.bits()));
            let handle = smithay::reexports::drm::control::from_u32(1).unwrap();
            let mut modes = super::ConnectorModes { handle, timings: vec![active, fallback] };
            output.add_mode(fallback.into());
            output.set_preferred(fallback.into());
            let info = |rig: &Rig| rig.state.output_infos().into_iter().find(|o| o.name == "DP-2").unwrap();
            let before = info(&rig);

            modes.refresh(&output, handle, &[active, native]);
            let now = info(&rig);
            assert_eq!((now.current_mode, now.position, now.scale), (before.current_mode, before.position, before.scale));
            assert_eq!(output.preferred_mode(), Some(native.into()));
            assert!(now.modes.contains(&configured_mode(native.into()).mode.unwrap()));
            assert!(rig.state.configure_output("DP-2", configured_mode(fallback.into())).is_err());
            assert_eq!(modes.find(native.into()), Some(native));
            rig.state.configure_output("DP-2", configured_mode(native.into())).unwrap();
            assert_eq!(output.current_mode(), Some(native.into()));

            // A second rescan drops even the mode on screen. Keep the
            // picture until the person chooses one still offered.
            modes.refresh(&output, handle, &[active]);
            assert_eq!(output.current_mode(), Some(native.into()));
            assert!(info(&rig).modes.contains(&configured_mode(native.into()).mode.unwrap()));
            modes.committed(&output, active.into());
            assert!(rig.state.configure_output("DP-2", configured_mode(native.into())).is_err());
        });
    }

    #[test]
    fn a_bandwidth_retry_leaves_switched_off_displays_dark() {
        use crate::test_panels::{Rig, isolated};
        isolated("udev::tests::a_bandwidth_retry_leaves_switched_off_displays_dark", || {
            let mut rig = Rig::start();
            let hdmi = rig.attach_sized("HDMI-A-1", 1920, 1080);
            let [panel, monitor] = [1, 2].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
            let screens = [(panel, &rig.panels[0]), (monitor, &hdmi)];
            let off = std::collections::HashSet::from([hdmi.name()]);
            let retry = super::fallback_frames(false, &off, screens);
            assert!(retry.frame_for(panel).is_some());
            assert!(retry.frame_for(monitor).is_none(), "an empty black frame turns a powered-off display back on");
            let asleep = super::fallback_frames(true, &off, screens);
            assert!(asleep.frame_for(panel).is_none() && asleep.frame_for(monitor).is_none());
            let awake = super::fallback_frames(false, &Default::default(), screens);
            assert!(awake.frame_for(panel).is_some() && awake.frame_for(monitor).is_some());
        });
    }

    #[test]
    fn late_monitor_identity_restores_its_resolution_unless_a_new_choice_was_made() {
        use crate::test_panels::{Rig, isolated};
        isolated("udev::tests::late_monitor_identity_restores_its_resolution_unless_a_new_choice_was_made", || {
            let mut rig = Rig::start();
            rig.state.backend_data.allow_resolution_change = true;
            let saved = super::WlMode { size: (1920, 1200).into(), refresh: 60_000 };
            let manual = super::WlMode { size: (1920, 1080).into(), refresh: 60_000 };
            rig.state.settings.display.outputs.insert("Studio Panel 17".into(), configured_mode(saved));

            for (serial, chose) in [("18", false), ("17", false), ("17", true)] {
                let output = rig.attach_as("DP-1", 3840, 2560, ("Unknown", "Unknown", "Unknown"));
                let native = output.current_mode().unwrap();
                output.add_mode(saved);
                output.add_mode(manual);
                if chose {
                    rig.state.configure_output("DP-1", configured_mode(manual)).unwrap();
                }
                rig.state.display_identified(&output, "Studio".into(), "Panel".into(), serial.into());
                let expected = if chose {
                    manual
                } else if serial == "17" {
                    saved
                } else {
                    native
                };
                assert_eq!(output.current_mode(), Some(expected));
                let settings = &rig.state.settings.display;
                let restart = settings.config("Studio Panel 17", "DP-1").unwrap();
                assert_eq!(restart.mode, configured_mode(if chose { manual } else { saved }).mode);
                if chose {
                    assert!(settings.config("Studio Panel 18", "DP-1").and_then(|c| c.mode).is_none());
                }
                rig.detach("DP-1");
            }
        });
    }

    #[test]
    fn reverting_before_identification_does_not_replace_the_monitors_saved_resolution() {
        use crate::test_panels::{Rig, isolated};
        isolated("udev::tests::reverting_before_identification_does_not_replace_the_monitors_saved_resolution", || {
            let mut rig = Rig::start();
            rig.state.backend_data.allow_resolution_change = true;
            let saved = super::WlMode { size: (1920, 1200).into(), refresh: 60_000 };
            let trial = super::WlMode { size: (1920, 1080).into(), refresh: 60_000 };
            let edit = super::WlMode { size: (1680, 1050).into(), refresh: 60_000 };
            for (undo, change_again) in [(false, false), (true, false), (true, true)] {
                rig.state.settings.display.outputs.insert("Studio Panel 17".into(), configured_mode(saved));
                let output = rig.attach_as("DP-1", 3840, 2560, ("Unknown", "Unknown", "Unknown"));
                let start = output.current_mode().unwrap();
                for mode in [saved, trial, edit] {
                    output.add_mode(mode);
                }
                let question = |revert| olo_protocol::ModePreview { id: [7; 16], revert };
                rig.state.configure_output_request("DP-1", configured_mode(trial), Some(question(false))).unwrap();
                // Selecting the startup size by hand and clicking Revert look
                // alike on screen. Only Revert gives the monitor its profile.
                rig.state.configure_output_request("DP-1", configured_mode(start), undo.then(|| question(true))).unwrap();
                assert_eq!(output.current_mode(), Some(start));
                if change_again {
                    rig.state.configure_output("DP-1", configured_mode(edit)).unwrap();
                }
                rig.state.display_identified(&output, "Studio".into(), "Panel".into(), "17".into());
                let expected = if change_again {
                    edit
                } else if undo {
                    saved
                } else {
                    start
                };
                assert_eq!(output.current_mode(), Some(expected));
                assert_eq!(rig.state.settings.display.outputs["Studio Panel 17"].mode, configured_mode(expected).mode);
                rig.detach("DP-1");
            }
        });
    }

    #[test]
    fn a_queued_display_preview_stays_on_its_connection_and_a_rate_keeps_its_resolution() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{ModePreview, OutputConfig, OutputEdit, Reply, Request};

        isolated("udev::tests::a_queued_display_preview_stays_on_its_connection_and_a_rate_keeps_its_resolution", || {
            let mut rig = Rig::start();
            rig.state.backend_data.allow_resolution_change = true;
            let (panel, _peer) = crate::ipc::Conn::test_pair();
            let connection = |rig: &mut Rig, name: &str| {
                let Some(Reply::Outputs { outputs }) = rig.state.handle_ipc(Request::Outputs, &panel) else { unreachable!() };
                outputs.iter().find(|o| o.name == name).unwrap().attachment
            };
            let request =
                |config, target, refresh_only| OutputEdit::Configure { config, preview: Some(ModePreview { id: [3; 16], revert: false }), refresh_only, source: None }.request("DP-1".into(), target);
            let refused = |rig: &mut Rig, output: &smithay::output::Output, stale| {
                let before = output.current_mode();
                let saved = rig.state.settings.display.clone();
                assert_eq!(rig.state.handle_ipc(stale, &panel), Some(Reply::Error { message: olo_protocol::settings_edit::CHANGED.into() }));
                assert_eq!(output.current_mode(), before);
                assert_eq!(rig.state.settings.display, saved);
            };

            let first = rig.attach_as("DP-1", 3840, 2560, ("Studio", "Panel", "17"));
            let faster = super::WlMode { size: (3840, 2560).into(), refresh: 120_000 };
            let smaller = super::WlMode { size: (1920, 1200).into(), refresh: 60_000 };
            first.add_mode(faster);
            first.add_mode(smaller);
            let original = connection(&mut rig, "DP-1");
            let rate = request(configured_mode(faster), original, true);
            rig.state.configure_output("DP-1", configured_mode(smaller)).unwrap();
            refused(&mut rig, &first, rate);
            // The same mode is still a valid explicit resolution choice.
            assert_eq!(rig.state.handle_ipc(request(configured_mode(faster), original, false), &panel), Some(Reply::Ok));
            assert_eq!(first.current_mode(), Some(faster));

            // Reconnecting a panel can reuse its Output and serial number.
            let mirror = OutputEdit::Configure { config: OutputConfig { mirror: Some("Studio Panel 17".into()), ..Default::default() }, preview: None, refresh_only: false, source: original }
                .request("DSI-1".into(), connection(&mut rig, "DSI-1"));
            rig.state.plug_display("DP-1", false).unwrap();
            rig.state.plug_display("DP-1", true).unwrap();
            refused(&mut rig, &first, request(configured_mode(smaller), original, false));
            refused(&mut rig, &first, request(OutputConfig { hdr: Some(true), ..Default::default() }, original, false));
            refused(&mut rig, &first, OutputEdit::Brightness { level: 0.4 }.request(first.name(), original));
            refused(&mut rig, &first, mirror);

            let delayed = request(configured_mode(faster), connection(&mut rig, "DP-1"), false);
            rig.detach("DP-1");
            let next = rig.attach_as("DP-1", 3840, 2560, ("Unknown", "Unknown", "Unknown"));
            next.add_mode(faster);
            refused(&mut rig, &next, delayed);
            // Identifying an attached monitor does not replace it.
            let rate = request(configured_mode(faster), connection(&mut rig, "DP-1"), true);
            rig.state.display_identified(&next, "Studio".into(), "Panel".into(), "42".into());
            assert_eq!(rig.state.handle_ipc(rate, &panel), Some(Reply::Ok));
            assert_eq!(next.current_mode(), Some(faster));
        });
    }

    #[test]
    fn closing_the_lid_reverts_only_the_hidden_display_preview() {
        use crate::test_panels::{Rig, isolated, settled};
        use olo_protocol::{ModePreview, OutputEdit, Reply};

        isolated("udev::tests::closing_the_lid_reverts_only_the_hidden_display_preview", || {
            let mut rig = Rig::start();
            let (prefs, _peer) = crate::ipc::Conn::test_pair();
            let panel = rig.panels[0].clone();
            let monitor = rig.attach("DP-1");
            let original = panel.current_mode().unwrap();
            let fast = super::WlMode { refresh: 120_000, ..original };
            for (i, output) in [&panel, &monitor].into_iter().enumerate() {
                output.add_mode(fast);
                let attachment = rig.state.output_infos().into_iter().find(|o| o.name == output.name()).unwrap().attachment;
                let preview = Some(ModePreview { id: [i as u8 + 1; 16], revert: false });
                let edit = OutputEdit::Configure { config: configured_mode(fast), preview, refresh_only: true, source: None };
                assert_eq!(rig.state.handle_ipc(edit.request(output.name(), attachment), &prefs), Some(Reply::Ok));
                assert_eq!(output.current_mode(), Some(fast));
            }
            rig.state.lid_changed(true);
            assert!(rig.state.output_infos().iter().all(|o| o.name != panel.name()));
            rig.state.lid_changed(false);
            assert_eq!(panel.current_mode(), Some(original));
            assert_eq!(monitor.current_mode(), Some(fast));
            rig.state.ipc_closed(&prefs);
            assert_eq!(monitor.current_mode(), Some(original));
            settled();
            let display = crate::desktop::load_settings().display;
            for output in [&panel, &monitor] {
                let saved = display.config(&crate::desktop::display_key(output), &output.name()).and_then(|c| c.mode);
                assert_ne!(saved, configured_mode(fast).mode);
            }
        });
    }

    #[test]
    fn only_a_kept_display_preview_survives_a_reload() {
        use crate::test_panels::{Rig, isolated, settled};
        use olo_protocol::{ModePreview, OutputConfig, OutputEdit, Reply, Request};

        isolated("udev::tests::only_a_kept_display_preview_survives_a_reload", || {
            let mut rig = Rig::start();
            rig.state.backend_data.allow_resolution_change = true;
            let display = rig.attach_sized("DP-1", 1920, 1080);
            crate::color::init(&display, Default::default(), true);
            let original = display.current_mode().unwrap();
            let small = super::WlMode { size: (1280, 800).into(), refresh: 60_000 };
            let faster = super::WlMode { refresh: 120_000, ..small };
            display.add_mode(small);
            display.add_mode(faster);
            let (prefs, _peer) = crate::ipc::Conn::test_pair();
            let (other, _peer2) = crate::ipc::Conn::test_pair();
            let attachment = rig.state.output_infos().into_iter().find(|o| o.name == "DP-1").unwrap().attachment.unwrap();
            let request =
                |config, n, revert| OutputEdit::Configure { config, preview: Some(ModePreview { id: [n; 16], revert }), refresh_only: false, source: None }.request(display.name(), Some(attachment));
            let keep = |n| Request::KeepOutputPreview { name: display.name(), attachment, id: [n; 16] };
            let key = crate::desktop::display_key(&display);
            let disk = || {
                settled();
                crate::desktop::load_settings().display.config(&key, "DP-1").unwrap()
            };
            rig.state.configure_output("DP-1", configured_mode(original)).unwrap();
            for mode in [small, faster] {
                assert_eq!(rig.state.handle_ipc(request(configured_mode(mode), 1, false), &prefs), Some(Reply::Ok));
                assert_eq!(display.current_mode(), Some(mode));
                assert_eq!(disk().mode, configured_mode(original).mode);
            }
            // A full save from another page and a clean server handoff
            // both keep the confirmed resolution.
            let mut settings = rig.state.settings.clone();
            settings.workspace_count += 1;
            let count = settings.workspace_count;
            rig.state.set_settings(settings);
            rig.state.save_handover();
            assert_eq!(disk().mode, configured_mode(original).mode);
            assert_eq!(crate::desktop::load_settings().workspace_count, count);
            assert_eq!(rig.state.handle_ipc(keep(1), &other), Some(Reply::Ok));
            assert_eq!(rig.state.handle_ipc(keep(2), &prefs), Some(Reply::Ok));
            assert_eq!(disk().mode, configured_mode(original).mode);
            assert_eq!(rig.state.handle_ipc(keep(1), &prefs), Some(Reply::Ok));
            assert_eq!(disk().mode, configured_mode(faster).mode);
            assert_eq!(rig.state.handle_ipc(request(configured_mode(original), 1, true), &prefs), Some(Reply::Ok));
            assert_eq!(display.current_mode(), Some(faster));

            // Preferences re-execs without closing the question. A later
            // direct mode choice must outlive that connection too.
            assert_eq!(rig.state.handle_ipc(request(configured_mode(small), 2, false), &prefs), Some(Reply::Ok));
            rig.state.configure_output("DP-1", configured_mode(small)).unwrap();
            let hdr = OutputConfig { hdr: Some(true), ..Default::default() };
            assert_eq!(rig.state.handle_ipc(request(hdr, 3, false), &prefs), Some(Reply::Ok));
            assert!(crate::color::applied(&display).hdr);
            rig.state.configure_output("DP-1", OutputConfig { sdr_nits: Some(300.0), ..Default::default() }).unwrap();
            assert_ne!(disk().hdr, Some(true));
            rig.state.ipc_closed(&prefs);
            assert!(!crate::color::applied(&display).hdr);
            assert_eq!(disk().sdr_nits, Some(300.0));
            assert_eq!(display.current_mode(), Some(small));
            assert_eq!(disk().mode, configured_mode(small).mode);

            // An older writer still saves immediately. Its Revert must
            // go back to the confirmed choice, never another trial.
            let legacy = |revert| Request::ConfigureOutput { name: display.name(), config: configured_mode(original), mode_preview: Some(ModePreview { id: [4; 16], revert }) };
            let (another, _peer3) = crate::ipc::Conn::test_pair();
            assert_eq!(rig.state.handle_ipc(request(configured_mode(faster), 6, false), &another), Some(Reply::Ok));
            assert_eq!(rig.state.handle_ipc(legacy(false), &other), Some(Reply::Ok));
            assert_eq!(disk().mode, configured_mode(original).mode);
            rig.state.ipc_closed(&another);
            assert_eq!(display.current_mode(), Some(original));
            assert_eq!(rig.state.handle_ipc(legacy(true), &other), Some(Reply::Ok));
            assert_eq!(disk().mode, configured_mode(small).mode);

            // A server can exit without any writer closing first.
            assert_eq!(rig.state.handle_ipc(legacy(false), &other), Some(Reply::Ok));
            assert_eq!(rig.state.handle_ipc(request(configured_mode(faster), 5, false), &other), Some(Reply::Ok));
            assert_eq!(display.current_mode(), Some(faster));
            drop(rig);
            let next = Rig::start();
            assert_eq!(next.state.settings.display.config(&key, "DP-1").unwrap().mode, configured_mode(original).mode);
        });
    }

    #[test]
    fn reverting_hdr_leaves_a_newer_choice_or_a_reconnected_display_alone() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{ModePreview, OutputConfig, OutputEdit, Reply};

        isolated("udev::tests::reverting_hdr_leaves_a_newer_choice_or_a_reconnected_display_alone", || {
            let mut rig = Rig::start();
            let display = rig.attach_as("DP-1", 1920, 1080, ("Unknown", "Unknown", "Unknown"));
            crate::color::init(&display, Default::default(), true);
            let (panel, _peer) = crate::ipc::Conn::test_pair();
            let original = rig.state.output_infos().into_iter().find(|o| o.name == "DP-1").unwrap().attachment;
            let hdr = |on| OutputConfig { hdr: Some(on), ..Default::default() };
            let question =
                |revert: bool| OutputEdit::Configure { config: hdr(!revert), preview: Some(ModePreview { id: [7; 16], revert }), refresh_only: false, source: None }.request(display.name(), original);
            let on = || crate::color::applied(&display).hdr;
            assert_eq!(rig.state.handle_ipc(question(false), &panel), Some(Reply::Ok));
            assert!(on());
            rig.state.display_identified(&display, "Studio".into(), "Panel".into(), "17".into());
            rig.state.configure_output("DP-1", OutputConfig { sdr_nits: Some(300.0), ..Default::default() }).unwrap();
            crate::test_panels::settled();
            assert_ne!(crate::desktop::load_settings().display.config("Studio Panel 17", "DP-1").unwrap().hdr, Some(true));
            assert_eq!(rig.state.handle_ipc(question(true), &panel), Some(Reply::Ok));
            assert!(!on());
            assert_eq!(crate::color::applied(&display).sdr_nits, 300.0);

            assert_eq!(rig.state.handle_ipc(question(false), &panel), Some(Reply::Ok));
            rig.state.configure_output("DP-1", hdr(true)).unwrap();
            assert_eq!(rig.state.handle_ipc(question(true), &panel), Some(Reply::Ok));
            // The confirmation can also arrive after the explicit choice.
            assert!(matches!(rig.state.handle_ipc(question(false), &panel), Some(Reply::Error { .. })));
            assert_eq!(rig.state.handle_ipc(question(true), &panel), Some(Reply::Ok));
            assert!(on());

            rig.state.configure_output("DP-1", hdr(false)).unwrap();
            assert_eq!(rig.state.handle_ipc(question(false), &panel), Some(Reply::Ok));
            let revert = question(true);
            rig.state.plug_display("DP-1", false).unwrap();
            rig.state.plug_display("DP-1", true).unwrap();
            rig.state.configure_output("DP-1", hdr(true)).unwrap();
            assert_eq!(rig.state.handle_ipc(revert, &panel), Some(Reply::Ok));
            assert!(on());
        });
    }

    #[test]
    fn reverting_a_preview_respects_the_choice_made_after_the_output_reply() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{ModePreview, Reply, Request};
        isolated("udev::tests::reverting_a_preview_respects_the_choice_made_after_the_output_reply", || {
            let mut rig = Rig::start();
            rig.state.backend_data.allow_resolution_change = true;
            let (panel, _panel_peer) = crate::ipc::Conn::test_pair();
            let (other, _other_peer) = crate::ipc::Conn::test_pair();
            let saved = super::WlMode { size: (1920, 1200).into(), refresh: 60_000 };
            let trial = super::WlMode { size: (1920, 1080).into(), refresh: 60_000 };
            let edit = super::WlMode { size: (1680, 1050).into(), refresh: 60_000 };
            let request = |mode, mode_preview| Request::ConfigureOutput { name: "DP-1".into(), config: configured_mode(mode), mode_preview };
            let question = |revert| Some(ModePreview { id: [23; 16], revert });
            let mut wrong = Vec::new();
            for case in ["manual", "same", "another preview", "late profile", "later settings", "later settings then identity"] {
                rig.state.settings.display.outputs.remove("DP-1");
                rig.state.settings.display.outputs.insert("Studio Panel 17".into(), configured_mode(saved));
                let output = rig.attach_as("DP-1", 3840, 2560, ("Unknown", "Unknown", "Unknown"));
                let start = output.current_mode().unwrap();
                for mode in [saved, trial, edit] {
                    output.add_mode(mode);
                }
                assert_eq!(rig.state.handle_ipc(request(trial, question(false)), &panel), Some(Reply::Ok));
                assert!(matches!(rig.state.handle_ipc(Request::Outputs, &panel), Some(Reply::Outputs { .. })));
                let (key, live, stored) = match case {
                    "late profile" => {
                        // The display now has a more recent profile than the panel saw.
                        rig.state.settings.display.outputs.insert("Studio Panel 17".into(), configured_mode(edit));
                        rig.state.display_identified(&output, "Studio".into(), "Panel".into(), "17".into());
                        ("Studio Panel 17", edit, edit)
                    }
                    "later settings" | "later settings then identity" => {
                        let mut settings = rig.state.told_settings();
                        settings.display.outputs.insert("DP-1".into(), configured_mode(edit));
                        assert_eq!(rig.state.handle_ipc(Request::SetSettings { settings }, &other), Some(Reply::Ok));
                        if case == "later settings" {
                            ("DP-1", trial, edit)
                        } else {
                            // An imported port setting is not the mode chosen on this monitor.
                            rig.state.display_identified(&output, "Studio".into(), "Panel".into(), "17".into());
                            ("Studio Panel 17", saved, saved)
                        }
                    }
                    _ => {
                        let chosen = if case == "manual" { edit } else { trial };
                        let later = (case == "another preview").then_some(ModePreview { id: [24; 16], revert: false });
                        assert_eq!(rig.state.handle_ipc(request(chosen, later), &other), Some(Reply::Ok));
                        ("DP-1", chosen, chosen)
                    }
                };
                let answer = rig.state.handle_ipc(request(start, question(true)), &panel);
                let mode = rig.state.settings.display.outputs.get(key).and_then(|c| c.mode.clone());
                if answer != Some(Reply::Ok) || output.current_mode() != Some(live) || mode != configured_mode(stored).mode {
                    wrong.push((case, answer, output.current_mode(), mode));
                }
                rig.detach("DP-1");
            }
            assert!(wrong.is_empty(), "a stale Revert changed the display or its saved profile: {wrong:?}");
        });
    }

    #[test]
    fn a_resolution_chosen_before_edid_belongs_only_to_the_confirmed_monitor() {
        use crate::test_panels::{Rig, isolated};
        isolated("udev::tests::a_resolution_chosen_before_edid_belongs_only_to_the_confirmed_monitor", || {
            let mut rig = Rig::start();
            rig.state.backend_data.allow_resolution_change = true;
            let old = super::WlMode { size: (1920, 1200).into(), refresh: 60_000 };
            let trial = super::WlMode { size: (1920, 1080).into(), refresh: 60_000 };
            let actual = super::WlMode { size: (1680, 1050).into(), refresh: 60_000 };
            let mut wrong = Vec::new();
            for case in ["unplug", "same", "other", "other port", "revert before", "revert after"] {
                let settings = &mut rig.state.settings.display.outputs;
                settings.remove("DP-1");
                settings.insert("Studio Panel 17".into(), configured_mode(old));
                settings.insert("Studio Panel 18".into(), configured_mode(actual));
                let output = rig.attach_as("DP-1", old.size.w, old.size.h, ("Studio", "Panel", "17"));
                crate::desktop::guess_monitor(&output);
                let shown = rig.state.output_infos().into_iter().find(|o| o.name == "DP-1").unwrap();
                assert_eq!((shown.key.as_str(), shown.make.as_str(), shown.model.as_str()), ("DP-1", "Unknown", "Unknown"));
                output.add_mode(trial);
                output.add_mode(actual);
                let question = |revert| Some(olo_protocol::ModePreview { id: [42; 16], revert });
                let preview = case.starts_with("revert");
                rig.state.configure_output_request("DP-1", configured_mode(trial), if preview { question(false) } else { None }).unwrap();
                assert_eq!(output.current_mode(), Some(trial));
                let pending = rig.state.settings.display.outputs["Studio Panel 17"].mode.clone();
                if case == "revert before" {
                    rig.state.configure_output_request("DP-1", configured_mode(old), question(true)).unwrap();
                    assert_eq!(output.current_mode(), Some(old));
                }
                if case == "other port" {
                    // The real Panel 17 has arrived on another connector.
                    let other = rig.attach_as("DP-2", old.size.w, old.size.h, ("Studio", "Panel", "17"));
                    assert!(rig.state.monitor_confirmed(&other, "Studio Panel 17"));
                    rig.detach("DP-2");
                }
                if case != "unplug" {
                    let serial = if case == "same" { "17" } else { "18" };
                    rig.state.display_identified(&output, "Studio".into(), "Panel".into(), serial.into());
                    if case == "revert after" {
                        rig.state.configure_output_request("DP-1", configured_mode(old), question(true)).unwrap();
                    }
                }
                let mode = output.current_mode();
                rig.detach("DP-1");
                let profiles = &rig.state.settings.display.outputs;
                let original = profiles["Studio Panel 17"].mode.clone();
                let confirmed = profiles["Studio Panel 18"].mode.clone();
                let first = if case == "same" { trial } else { old };
                let second = if matches!(case, "other" | "other port") { trial } else { actual };
                if pending != configured_mode(old).mode
                    || original != configured_mode(first).mode
                    || confirmed != configured_mode(second).mode
                    || profiles.get("DP-1").and_then(|c| c.mode.as_ref()).is_some()
                    || mode != Some(if preview { actual } else { trial })
                {
                    wrong.push((case, pending, original, confirmed, mode));
                }
            }
            assert!(wrong.is_empty(), "the wrong profile owns the choice: {wrong:?}");
        });
    }

    #[test]
    fn only_an_import_changing_the_confirmed_monitors_mode_supersedes_a_waiting_choice() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{ModePreview, Reply, Request};
        isolated("udev::tests::only_an_import_changing_the_confirmed_monitors_mode_supersedes_a_waiting_choice", || {
            let mut rig = Rig::start();
            rig.state.backend_data.allow_resolution_change = true;
            let (other, _peer) = crate::ipc::Conn::test_pair();
            let old = super::WlMode { size: (1920, 1200).into(), refresh: 60_000 };
            let trial = super::WlMode { size: (1920, 1080).into(), refresh: 60_000 };
            let imported = super::WlMode { size: (1680, 1050).into(), refresh: 60_000 };
            for (guessed, changed) in [(true, "Studio Panel 17"), (true, "Studio Panel 18"), (false, "Studio Panel 17"), (false, "Studio Panel 18")] {
                let settings = &mut rig.state.settings.display.outputs;
                settings.remove("DP-1");
                for key in ["Studio Panel 17", "Studio Panel 18"] {
                    settings.insert(key.into(), configured_mode(old));
                }
                let identity = if guessed { ("Studio", "Panel", "17") } else { ("Unknown", "Unknown", "Unknown") };
                let output = rig.attach_as("DP-1", old.size.w, old.size.h, identity);
                if guessed {
                    crate::desktop::guess_monitor(&output);
                }
                output.add_mode(trial);
                output.add_mode(imported);
                let preview = ModePreview { id: [55; 16], revert: false };
                rig.state.configure_output_request("DP-1", configured_mode(trial), Some(preview)).unwrap();
                let before = rig.state.told_settings();
                let mut settings = before.clone();
                settings.display.outputs.insert(changed.into(), configured_mode(imported));
                settings.display.outputs.get_mut("Studio Panel 18").unwrap().scale = Some(1.5);
                let request = if changed == "Studio Panel 17" { Request::SetSettings { settings } } else { Request::EditSettings { before: Box::new(before), settings: Box::new(settings) } };
                assert_eq!(rig.state.handle_ipc(request, &other), Some(Reply::Ok));
                rig.state.display_identified(&output, "Studio".into(), "Panel".into(), "18".into());
                let expected = if changed == "Studio Panel 17" { trial } else { imported };
                let settings = &rig.state.settings.display.outputs;
                assert_eq!(settings[changed].mode, configured_mode(imported).mode, "the imported change to {changed} was lost");
                assert!(settings.get("DP-1").and_then(|c| c.mode.as_ref()).is_none(), "the trial stayed on the port");
                assert_eq!(settings["Studio Panel 18"].scale, Some(1.5));
                assert_eq!(settings["Studio Panel 18"].mode, configured_mode(expected).mode);
                assert_eq!(output.current_mode(), Some(expected));
                rig.detach("DP-1");
            }
        });
    }

    #[test]
    fn a_monitor_without_a_serial_has_the_same_name_after_a_late_edid() {
        use crate::test_panels::{Rig, isolated};
        isolated("udev::tests::a_monitor_without_a_serial_has_the_same_name_after_a_late_edid", || {
            let mut rig = Rig::start();
            let output = rig.attach_sized("DP-1", 1920, 1080);
            let drm = (Some("PNP(AOC)".into()), Some("Panel".into()), None);
            let sysfs = || Some(olo_system::edid::Edid { maker: "AOC".into(), model: Some("Panel".into()), serial: None });
            let (make, model, serial) = super::monitor_identity(Some(drm), sysfs).unwrap();
            rig.state.display_identified(&output, make, model, serial);
            assert_eq!(crate::desktop::display_identity(&output), ("PNP(AOC)".into(), "Panel".into(), "Unknown".into()));
            assert_eq!(crate::desktop::display_key(&output), "DP-1");
        });
    }

    #[test]
    fn a_display_waiting_for_a_crtc_can_use_the_one_its_sibling_frees() {
        let connector = smithay::reexports::drm::control::from_u32(1).unwrap();
        let crtc = smithay::reexports::drm::control::from_u32(2).unwrap();
        let mut setup = super::OutputSetup::default();
        let modes = test_modes();
        assert_eq!(setup.scan_action(ConnectorChange::Connected, connector, None, &modes), None);
        assert_eq!(setup.scan_action(ConnectorChange::ModesChanged, connector, Some(crtc), &modes), Some(ConnectorAction::Connect(crtc)));
    }

    #[test]
    fn a_rejected_fallback_mode_cannot_set_a_new_monitors_scale() {
        use crate::test_panels::{Rig, TestBackend, isolated};
        isolated("udev::tests::a_rejected_fallback_mode_cannot_set_a_new_monitors_scale", || {
            let mut rig = Rig::start();
            let mut settings = olo_protocol::Settings::default();
            let mut setup = super::OutputSetup::default();
            let connector = smithay::reexports::drm::control::from_u32(1).unwrap();
            let [fallback, native] = test_modes();
            let name = "HDMI-A-1";
            let mut physical = rig.panels[0].physical_properties();
            physical.size = (309, 174).into();
            for (mode, outcome) in [(fallback, Err("mode rejected")), (native, Ok(()))] {
                let (output, _, preferred) = super::prepare_output(&mut setup, connector, name.into(), physical.clone(), &[mode], None, None).unwrap();
                let fitted = olo_protocol::fitted_scale(preferred.size.into(), physical.size.into());
                let result = super::initialize_and_publish::<TestBackend, _, _>(&mut setup, connector, &rig.state.display_handle, &mut rig.state.space, &output, || {
                    super::initialize_at_scale(&output, &mut settings, None, false, name, fitted, || outcome)
                });
                assert_eq!(result.map(|(ready, _)| ready), outcome);
                if outcome.is_err() {
                    assert!(settings.display.config(name, name).is_none());
                } else {
                    assert_eq!(settings.display.scale_for(name, name), 1.25);
                    assert_eq!(output.current_scale().fractional_scale(), 1.25);
                }
            }
        });
    }

    #[test]
    fn drm_output_must_accept_the_mode_before_windows_return() {
        use crate::{
            desktop::OutputGlobal,
            input_handler::touch_input_tests::Window,
            test_panels::{Rig, TestBackend, isolated},
        };
        isolated("udev::tests::drm_output_must_accept_the_mode_before_windows_return", || {
            let mut rig = Rig::start();
            rig.state.settings.display.scale = 1.0;
            rig.state.displays_changed();
            let monitor = rig.attach_sized("HDMI-A-1", 1024, 768);
            let _client = Window::framed(&mut rig, 1);
            let w = rig.state.space.elements().next().unwrap().clone();
            w.meta().placed.set(true);
            rig.state.run_shortcut(olo_protocol::Shortcut::NextDisplay, Some(w.clone()));
            assert_eq!(rig.state.display_of(&w).as_ref(), Some(&monitor));
            rig.detach("HDMI-A-1");
            let panel = rig.state.display_of(&w).unwrap();
            assert_ne!(panel, monitor);

            let connector = smithay::reexports::drm::control::from_u32(1).unwrap();
            let crtc = smithay::reexports::drm::control::from_u32(2).unwrap();
            let mut setup = super::OutputSetup::default();
            let [rejected_mode, working_mode] = test_modes();
            assert_eq!(setup.scan_action(ConnectorChange::Connected, connector, Some(crtc), &[]), Some(ConnectorAction::Connect(crtc)));
            assert!(super::prepare_output(&mut setup, connector, monitor.name(), monitor.physical_properties(), &[], None, None).is_none());
            assert_eq!(rig.state.display_of(&w).as_ref(), Some(&panel));

            for (mode, outcome) in [(rejected_mode, Err("mode rejected")), (working_mode, Ok(()))] {
                assert_eq!(setup.scan_action(ConnectorChange::ModesChanged, connector, Some(crtc), &[mode]), Some(ConnectorAction::Connect(crtc)));
                setup.forget(connector);
                let (returning, chosen, _) = super::prepare_output(&mut setup, connector, monitor.name(), monitor.physical_properties(), &[mode], None, None).unwrap();
                assert_eq!(chosen, mode);
                returning.change_current_state(None, None, None, Some(monitor.current_location()));
                let result = super::initialize_and_publish::<TestBackend, _, _>(&mut setup, connector, &rig.state.display_handle, &mut rig.state.space, &returning, || outcome);
                assert_eq!(result, outcome);
                rig.state.displays_settled();
                let published = returning.user_data().get::<OutputGlobal>().is_some_and(|g| g.0.borrow().is_some());
                let mapped = rig.state.space.output_geometry(&returning).is_some();
                let expected = if outcome.is_ok() { &returning } else { &panel };
                assert_eq!(published, outcome.is_ok());
                assert_eq!(mapped, outcome.is_ok());
                assert_eq!(rig.state.display_of(&w).as_ref(), Some(expected));
            }
            assert_eq!(rig.state.space.outputs().filter(|output| output.name() == monitor.name()).count(), 1);
            assert_eq!(setup.scan_action(ConnectorChange::ModesChanged, connector, Some(crtc), &[rejected_mode, working_mode]), None);
        });
    }

    #[test]
    fn unplugging_a_display_that_failed_setup_cancels_its_retry() {
        use crate::test_panels::{Rig, TestBackend, isolated};
        isolated("udev::tests::unplugging_a_display_that_failed_setup_cancels_its_retry", || {
            let mut rig = Rig::start();
            let connector = smithay::reexports::drm::control::from_u32(1).unwrap();
            let crtc = smithay::reexports::drm::control::from_u32(2).unwrap();
            let mut setup = super::OutputSetup::default();
            let [rejected_mode, working_mode] = test_modes();
            for disconnected_crtc in [Some(crtc), None] {
                assert_eq!(setup.scan_action(ConnectorChange::Connected, connector, Some(crtc), &[rejected_mode]), Some(ConnectorAction::Connect(crtc)));
                let (output, _, _) = super::prepare_output(&mut setup, connector, "HDMI-A-1".into(), rig.panels[0].physical_properties(), &[rejected_mode], None, None).unwrap();
                let result = super::initialize_and_publish::<TestBackend, (), _>(&mut setup, connector, &rig.state.display_handle, &mut rig.state.space, &output, || Err("mode rejected"));
                assert_eq!(result, Err("mode rejected"));
                assert_eq!(setup.scan_action(ConnectorChange::ModesChanged, connector, Some(crtc), &[working_mode]), Some(ConnectorAction::Connect(crtc)));
                assert_eq!(setup.scan_action(ConnectorChange::ModesChanged, connector, None, &[working_mode]), None);
                assert_eq!(setup.scan_action(ConnectorChange::Disconnected, connector, disconnected_crtc, &[]), disconnected_crtc.map(ConnectorAction::Disconnect));
                assert_eq!(setup.scan_action(ConnectorChange::ModesChanged, connector, Some(crtc), &[working_mode]), None, "a disconnected display cannot retry setup");
            }
        });
    }

    #[test]
    fn a_working_tile_stays_mapped_until_the_whole_display_is_ready() {
        use crate::test_panels::{Rig, TestBackend, isolated};
        isolated("udev::tests::a_working_tile_stays_mapped_until_the_whole_display_is_ready", || {
            let mut rig = Rig::start();
            let tile = rig.attach_sized("DP-1", 2560, 2880);
            let connector = smithay::reexports::drm::control::from_u32(1).unwrap();
            let crtc = smithay::reexports::drm::control::from_u32(2).unwrap();
            let mut setup = super::OutputSetup::default();
            let ([_, whole_tile], [tile_mode, _, whole_mode]) = tiled_display();
            let physical = tile.physical_properties();
            let mut try_setup = |rig: &mut Rig, change, modes: &[super::DrmMode], result| {
                assert_eq!(setup.scan_action(change, connector, Some(crtc), modes), Some(ConnectorAction::Connect(crtc)));
                setup.forget(connector);
                let (output, selected, _) = super::prepare_output(&mut setup, connector, "DP-2".into(), physical.clone(), modes, None, None).unwrap();
                let result = super::initialize_and_publish::<TestBackend, _, _>(&mut setup, connector, &rig.state.display_handle, &mut rig.state.space, &output, || result);
                result.ok().map(|()| selected)
            };
            assert!(try_setup(&mut rig, ConnectorChange::Connected, &[tile_mode], Err("tile mode rejected")).is_none());
            // The scanner now reports a whole mode for the connector
            // whose tile mode failed. DP-1 is its active sibling.
            super::set_up_with_tiles(&mut rig, Some(whole_tile), |rig| try_setup(rig, ConnectorChange::ModesChanged, &[whole_mode], Err("whole mode rejected")), |rig| rig.detach("DP-1"));
            assert!(rig.state.space.output_geometry(&tile).is_some(), "rejecting the whole mode must leave the working tile mapped");
            assert!(!rig.state.space.outputs().any(|output| output.name() == "DP-2"));

            super::set_up_with_tiles(&mut rig, Some(whole_tile), |_| None, |rig| rig.detach("DP-1"));
            assert!(rig.state.space.output_geometry(&tile).is_some(), "a deferred setup must leave the working tile mapped");
            super::set_up_with_tiles(&mut rig, Some(whole_tile), |rig| try_setup(rig, ConnectorChange::ModesChanged, &[whole_mode, tile_mode], Ok(())), |rig| rig.detach("DP-1"));
            assert!(rig.state.space.outputs().any(|output| output.name() == "DP-2"));
            assert!(rig.state.space.output_geometry(&tile).is_none());
        });
    }

    #[test]
    fn an_unpublished_whole_connector_cannot_strand_its_sibling() {
        use crate::test_panels::{Rig, TestBackend, isolated};
        isolated("udev::tests::an_unpublished_whole_connector_cannot_strand_its_sibling", || {
            let mut rig = Rig::start();
            let ([left, right], [rejected_mode, working_mode, whole_mode]) = tiled_display();
            let [tile, whole] = [1, 2].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
            let [tile_crtc, whole_crtc] = [3, 4].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
            let mut setup = super::OutputSetup::default();
            let physical = rig.panels[0].physical_properties();

            assert_eq!(setup.scan_action(ConnectorChange::Connected, tile, Some(tile_crtc), &[]), Some(ConnectorAction::Connect(tile_crtc)));
            assert!(super::prepare_output(&mut setup, tile, "DP-1".into(), physical.clone(), &[], None, None).is_none());

            assert_eq!(setup.scan_action(ConnectorChange::Connected, whole, Some(whole_crtc), &[whole_mode]), Some(ConnectorAction::Connect(whole_crtc)));
            let (output, _, _) = super::prepare_output(&mut setup, whole, "DP-2".into(), physical.clone(), &[whole_mode], None, None).unwrap();
            let result = super::initialize_and_publish::<TestBackend, (), _>(&mut setup, whole, &rig.state.display_handle, &mut rig.state.space, &output, || Err("whole mode rejected"));
            assert_eq!(result, Err("whole mode rejected"));
            assert!(rig.state.space.output_geometry(&output).is_none());

            let mut group = vec![
                super::TileMember { connector: tile, tile: left, published_mode: None, powered_on: false },
                super::TileMember { connector: whole, tile: right, published_mode: None, powered_on: false },
            ];
            let mut covered = super::CoveredTiles::default();
            let mut attempts = Vec::new();
            for (mode, outcome) in [(rejected_mode, Err("tile mode rejected")), (working_mode, Ok(()))] {
                if outcome.is_ok() {
                    assert_eq!(setup.scan_action(ConnectorChange::Disconnected, whole, Some(whole_crtc), &[]), Some(ConnectorAction::Disconnect(whole_crtc)));
                    group.retain(|member| member.connector != whole);
                }
                if setup.scan_action(ConnectorChange::ModesChanged, tile, Some(tile_crtc), &[mode]) == Some(ConnectorAction::Connect(tile_crtc)) {
                    setup.forget(tile);
                    if !covered.cover_if_whole_is_live(&group, tile) {
                        let (output, selected, _) = super::prepare_output(&mut setup, tile, "DP-1".into(), physical.clone(), &[mode], None, None).unwrap();
                        attempts.push(selected);
                        let result = super::initialize_and_publish::<TestBackend, _, _>(&mut setup, tile, &rig.state.display_handle, &mut rig.state.space, &output, || outcome);
                        assert_eq!(result, outcome);
                    }
                }
            }
            assert_eq!(attempts, [rejected_mode, working_mode], "a failed whole connector must not stop its sibling's retries");
            assert!(rig.state.space.outputs().any(|output| output.name() == "DP-1"));
            assert!(covered.uncover(whole, None).is_empty());
        });
    }

    #[test]
    fn a_saved_tile_mode_keeps_the_working_sibling_mapped() {
        use crate::test_panels::{Rig, TestBackend, isolated};
        isolated("udev::tests::a_saved_tile_mode_keeps_the_working_sibling_mapped", || {
            let mut rig = Rig::start();
            let tile = rig.attach_sized("DP-1", 2560, 2880);
            let ([_, whole_tile], [rejected_mode, tile_mode, whole_mode]) = tiled_display();
            let connector = smithay::reexports::drm::control::from_u32(1).unwrap();
            let crtc = smithay::reexports::drm::control::from_u32(2).unwrap();
            let mut setup = super::OutputSetup::default();
            let physical = tile.physical_properties();
            assert_eq!(setup.scan_action(ConnectorChange::Connected, connector, Some(crtc), &[rejected_mode]), Some(ConnectorAction::Connect(crtc)));
            let (output, _, _) = super::prepare_output(&mut setup, connector, "DP-2".into(), physical.clone(), &[rejected_mode], None, None).unwrap();
            let result = super::initialize_and_publish::<TestBackend, (), _>(&mut setup, connector, &rig.state.display_handle, &mut rig.state.space, &output, || Err("mode rejected"));
            assert_eq!(result, Err("mode rejected"));

            let modes = [whole_mode, tile_mode];
            let config = olo_protocol::OutputConfig { mode: Some(olo_protocol::Mode { width: 2560, height: 2880, refresh: super::WlMode::from(tile_mode).refresh }), ..Default::default() };
            assert_eq!(setup.scan_action(ConnectorChange::ModesChanged, connector, Some(crtc), &modes), Some(ConnectorAction::Connect(crtc)));
            setup.forget(connector);
            super::set_up_with_tiles(
                &mut rig,
                Some(whole_tile),
                |rig| {
                    let (output, selected, _) = super::prepare_output(&mut setup, connector, "DP-2".into(), physical, &modes, Some(&config), None).unwrap();
                    assert_eq!(selected, tile_mode);
                    super::initialize_and_publish::<TestBackend, _, ()>(&mut setup, connector, &rig.state.display_handle, &mut rig.state.space, &output, || Ok(())).ok().map(|()| selected)
                },
                |rig| rig.detach("DP-1"),
            );
            assert!(rig.state.space.outputs().any(|output| output.name() == "DP-2"));
            assert!(rig.state.space.output_geometry(&tile).is_some(), "an accepted tile mode must not remove the working sibling");
        });
    }

    #[test]
    fn a_live_whole_display_covers_a_late_tile_until_disconnect() {
        use crate::test_panels::{Rig, TestBackend, isolated};
        isolated("udev::tests::a_live_whole_display_covers_a_late_tile_until_disconnect", || {
            let mut rig = Rig::start();
            let ([left, right], [_, tile_mode, _]) = tiled_display();
            let whole_output = rig.attach_sized("DP-2", 5120, 2880);
            let [tile, whole] = [1, 2].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
            let mut setup = super::OutputSetup::default();
            let mut covered = super::CoveredTiles::default();
            let tile_crtc = smithay::reexports::drm::control::from_u32(3).unwrap();
            let group = [
                super::TileMember { connector: tile, tile: left, published_mode: None, powered_on: false },
                super::TileMember { connector: whole, tile: right, published_mode: whole_output.current_mode(), powered_on: true },
            ];
            assert_eq!(setup.scan_action(ConnectorChange::Connected, tile, Some(tile_crtc), &[tile_mode]), Some(ConnectorAction::Connect(tile_crtc)));
            assert!(covered.cover_if_whole_is_live(&group, tile));
            assert!(!rig.state.space.outputs().any(|output| output.name() == "DP-1"));

            let [other_tile, other_whole] = [10, 11].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
            covered.cover(other_tile, other_whole);
            rig.detach("DP-2");
            let back = covered.uncover(whole, None);
            assert_eq!(back, [tile]);
            assert_eq!(covered.uncover(other_whole, Some(right)), [other_tile]);
            assert_eq!(covered.restore_mode(other_tile), Some(right));
            assert_eq!(covered.uncover(other_whole, None), [other_tile]);
            assert_eq!(covered.restore_mode(other_tile), None);
            for connector in back {
                let (output, _, _) = super::prepare_output(&mut setup, connector, "DP-1".into(), whole_output.physical_properties(), &[tile_mode], None, None).unwrap();
                super::initialize_and_publish::<TestBackend, (), ()>(&mut setup, connector, &rig.state.display_handle, &mut rig.state.space, &output, || Ok(())).unwrap();
            }
            assert!(rig.state.space.outputs().any(|output| output.name() == "DP-1"));
        });
    }

    #[derive(Default)]
    struct FixtureTiles {
        setup: super::OutputSetup,
        covered: super::CoveredTiles,
    }

    fn fixture_tiles(output: &super::Output) -> &std::cell::RefCell<FixtureTiles> {
        output.user_data().insert_if_missing(std::cell::RefCell::<FixtureTiles>::default);
        output.user_data().get().unwrap()
    }

    fn fixture_tile_group(state: &super::AnvilState<crate::test_panels::TestBackend>, sibling: Option<&super::Output>, owner: &super::Output) -> [super::TileMember; 2] {
        use super::Backend as _;
        let (tiles, _) = tiled_display();
        let connectors = [1, 2].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
        std::array::from_fn(|index| {
            let output = [sibling, Some(owner)][index];
            super::TileMember {
                connector: connectors[index],
                tile: tiles[index],
                published_mode: output.and_then(|output| output.current_mode()),
                powered_on: output.is_some_and(|output| state.backend_data.output_on(output)),
            }
        })
    }

    fn fixture_tile_commit(state: &mut super::AnvilState<crate::test_panels::TestBackend>, output: &super::Output, previous: super::WlMode, was_on: bool) -> bool {
        use super::Backend as _;
        let ([_, right], [_, tile_mode, whole_mode]) = tiled_display();
        let sibling = state.backend_data.test_display("DP-1").ok().or_else(|| state.space.outputs().find(|output| output.name() == "DP-1").cloned());
        let [connector, whole] = [1, 2].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
        let now_on = state.backend_data.output_on(output);
        let mut fixture = fixture_tiles(output).borrow_mut();
        let FixtureTiles { setup, covered } = &mut *fixture;
        match super::tile_mode_change(right, (previous, was_on), (output.current_mode().unwrap(), now_on)) {
            Some(super::TileModeChange::Cover) => {
                let Some(sibling) = sibling.filter(|sibling| state.space.output_geometry(sibling).is_some()) else { return false };
                covered.cover(connector, whole);
                state.test_display_gone(&sibling);
            }
            Some(super::TileModeChange::Uncover) => {
                let group = fixture_tile_group(state, sibling.as_ref().filter(|sibling| state.space.output_geometry(sibling).is_some()), output);
                let back = covered.uncover_as_tiles(whole, right, &group, setup);
                let Some(sibling) = sibling.filter(|_| back.contains(&connector)) else { return false };
                let saved = configured_mode(whole_mode.into());
                let (restored, selected, _) =
                    super::prepare_output(setup, connector, sibling.name(), sibling.physical_properties(), &[whole_mode, tile_mode], Some(&saved), covered.restore_mode(connector)).unwrap();
                assert!(restored.modes().contains(&whole_mode.into()));
                sibling.change_current_state(Some(selected.into()), None, None, None);
                state.plug_display("DP-1", true).unwrap();
                covered.forget(connector);
            }
            _ => return false,
        }
        true
    }

    fn configured_mode(mode: super::WlMode) -> olo_protocol::OutputConfig {
        olo_protocol::OutputConfig { mode: Some(olo_protocol::Mode { width: mode.size.w, height: mode.size.h, refresh: mode.refresh }), ..Default::default() }
    }

    #[test]
    fn a_mode_change_covers_a_sibling_only_after_the_configuration_commits() {
        use crate::test_panels::{Rig, isolated};
        isolated("udev::tests::a_mode_change_covers_a_sibling_only_after_the_configuration_commits", || {
            let mut rig = Rig::start();
            let a = rig.attach_sized("DP-1", 2560, 2880);
            let b = rig.attach_sized("DP-2", 2560, 2880);
            let other = rig.attach("DP-3");
            let (_, [_, _, whole]) = tiled_display();
            let whole = super::WlMode::from(whole);
            let tile = b.current_mode().unwrap();
            b.add_mode(whole);
            rig.state.backend_data.allow_resolution_change = true;
            rig.state.backend_data.on_mode_commit = Some(fixture_tile_commit);

            rig.state.backend_data.refused_refresh = Some(whole.refresh);
            assert!(rig.state.configure_output("DP-2", configured_mode(whole)).unwrap_err().contains("refused that refresh"));
            assert_eq!(b.current_mode(), Some(tile));
            assert!(rig.state.space.output_geometry(&a).is_some());
            rig.state.backend_data.refused_refresh = None;

            rig.state.backend_data.refuses_vrr = true;
            let mut refused = configured_mode(whole);
            refused.vrr = Some(true);
            assert!(rig.state.configure_output("DP-2", refused).unwrap_err().contains("vary its refresh"));
            assert_eq!(b.current_mode(), Some(tile));
            assert!(rig.state.space.output_geometry(&a).is_some());

            rig.state.configure_output("DP-2", configured_mode(whole)).unwrap();
            assert_eq!(b.current_mode(), Some(whole));
            assert!(rig.state.space.output_geometry(&a).is_none(), "an accepted whole mode must cover its sibling");
            assert!(rig.state.space.output_geometry(&other).is_some());
        });
    }

    #[test]
    fn a_mode_change_restores_a_covered_sibling_in_tile_mode() {
        use crate::test_panels::{Rig, isolated};
        isolated("udev::tests::a_mode_change_restores_a_covered_sibling_in_tile_mode", || {
            let mut rig = Rig::start();
            let a = rig.attach_sized("DP-1", 2560, 2880);
            let b = rig.attach_sized("DP-2", 5120, 2880);
            let (_, [_, tile, whole]) = tiled_display();
            let (tile, whole) = (super::WlMode::from(tile), super::WlMode::from(whole));
            a.add_mode(whole);
            a.set_preferred(whole);
            b.add_mode(tile);
            b.change_current_state(Some(whole), None, None, None);
            rig.state.test_display_gone(&a);
            let [tile_handle, whole_handle] = [1, 2].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
            fixture_tiles(&b).borrow_mut().covered.cover(tile_handle, whole_handle);
            rig.state.backend_data.allow_resolution_change = true;
            rig.state.backend_data.on_mode_commit = Some(fixture_tile_commit);
            rig.state.backend_data.refuses_vrr = true;
            let mut refused = configured_mode(tile);
            refused.vrr = Some(true);
            assert!(rig.state.configure_output("DP-2", refused).unwrap_err().contains("vary its refresh"));
            assert_eq!(b.current_mode(), Some(whole));
            assert!(rig.state.space.output_geometry(&a).is_none());

            rig.state.configure_output("DP-2", configured_mode(tile)).unwrap();
            assert_eq!(b.current_mode(), Some(tile));
            assert!(rig.state.space.output_geometry(&a).is_some(), "leaving the whole mode must restore its sibling");
            assert_eq!(a.current_mode(), Some(tile));
            assert!(a.modes().contains(&whole));
        });
    }

    fn check_enabling_a_whole_output(case: &str, choose_while_off: bool) {
        use super::Backend as _;
        use crate::test_panels::{Rig, isolated};
        isolated(case, || {
            let mut rig = Rig::start();
            let a = rig.attach_sized("DP-1", 2560, 2880);
            let b = rig.attach_sized("DP-2", 2560, 2880);
            let (_, [_, _, whole]) = tiled_display();
            let whole = super::WlMode::from(whole);
            b.add_mode(whole);
            rig.state.backend_data.allow_resolution_change = true;
            rig.state.backend_data.on_mode_commit = Some(fixture_tile_commit);

            let off = olo_protocol::OutputConfig { enabled: Some(false), ..Default::default() };
            rig.state.configure_output("DP-2", off.clone()).unwrap();
            assert!(!rig.state.backend_data.output_on(&b));
            assert!(rig.state.space.output_geometry(&a).is_some());
            let mut on = olo_protocol::OutputConfig { enabled: Some(true), ..Default::default() };
            if choose_while_off {
                rig.state.configure_output("DP-2", configured_mode(whole)).unwrap();
                assert_eq!(b.current_mode(), Some(whole));
                assert!(!rig.state.backend_data.output_on(&b));
                assert!(rig.state.space.output_geometry(&a).is_some());
            } else {
                on.mode = configured_mode(whole).mode;
            }
            rig.state.configure_output("DP-2", on).unwrap();
            assert_eq!(b.current_mode(), Some(whole));
            assert!(rig.state.backend_data.output_on(&b));
            assert!(rig.state.space.output_geometry(&b).is_some());
            assert!(rig.state.space.output_geometry(&a).is_none(), "a whole output must cover the sibling when it turns on");

            rig.state.configure_output("DP-2", off).unwrap();
            assert!(!rig.state.backend_data.output_on(&b));
            assert!(rig.state.space.output_geometry(&a).is_none(), "powering off a whole output must not uncover its sibling");
        });
    }

    #[test]
    fn enabling_and_choosing_whole_in_one_configuration_covers_the_sibling() {
        check_enabling_a_whole_output("udev::tests::enabling_and_choosing_whole_in_one_configuration_covers_the_sibling", false);
    }

    #[test]
    fn enabling_an_output_already_configured_to_whole_covers_the_sibling() {
        check_enabling_a_whole_output("udev::tests::enabling_an_output_already_configured_to_whole_covers_the_sibling", true);
    }

    #[test]
    fn a_failed_sibling_can_retry_as_a_tile_after_leaving_whole_mode() {
        use crate::test_panels::{Rig, TestBackend, isolated};
        isolated("udev::tests::a_failed_sibling_can_retry_as_a_tile_after_leaving_whole_mode", || {
            let mut rig = Rig::start();
            let ([left, _], [rejected_mode, tile_mode, whole_mode]) = tiled_display();
            let b = rig.attach_sized("DP-2", 5120, 2880);
            b.add_mode(tile_mode.into());
            b.change_current_state(Some(whole_mode.into()), None, None, None);
            rig.state.backend_data.allow_resolution_change = true;
            rig.state.backend_data.on_mode_commit = Some(fixture_tile_commit);
            let a = smithay::reexports::drm::control::from_u32(1).unwrap();
            let crtc = smithay::reexports::drm::control::from_u32(3).unwrap();
            let mut physical = b.physical_properties();
            physical.serial_number = "DP-1".into();
            let fixture = fixture_tiles(&b);
            {
                let mut before = fixture.borrow_mut();
                let (output, _, _) = super::prepare_output(&mut before.setup, a, "DP-1".into(), physical.clone(), &[rejected_mode], None, None).unwrap();
                let rejected = super::initialize_and_publish::<TestBackend, (), _>(&mut before.setup, a, &rig.state.display_handle, &mut rig.state.space, &output, || Err("mode rejected"));
                assert_eq!(rejected, Err("mode rejected"));
            }

            rig.state.configure_output("DP-2", configured_mode(tile_mode.into())).unwrap();
            let mut after = fixture.borrow_mut();
            let offered = [whole_mode, tile_mode];
            assert_eq!(after.setup.scan_action(ConnectorChange::ModesChanged, a, Some(crtc), &offered), Some(ConnectorAction::Connect(crtc)));
            assert!(!after.covered.cover_if_whole_is_live(&fixture_tile_group(&rig.state, None, &b), a));
            let restore_as = after.covered.restore_mode(a);
            super::set_up_with_tiles(
                &mut rig,
                Some(left),
                |rig| {
                    let (output, selected, _) = super::prepare_output(&mut after.setup, a, "DP-1".into(), physical, &offered, None, restore_as).unwrap();
                    super::initialize_and_publish::<TestBackend, _, ()>(&mut after.setup, a, &rig.state.display_handle, &mut rig.state.space, &output, || Ok(())).ok().map(|()| selected)
                },
                |rig| rig.detach("DP-2"),
            );
            assert!(rig.state.space.output_geometry(&b).is_some(), "a retry must not undo the requested tile arrangement");
            let restored = rig.state.space.outputs().find(|output| output.name() == "DP-1").unwrap();
            assert_eq!(restored.current_mode(), Some(tile_mode.into()));
            assert!(restored.modes().contains(&whole_mode.into()));
        });
    }

    #[test]
    fn an_output_configured_to_whole_while_off_does_not_block_a_tile_retry() {
        use super::Backend as _;
        use crate::test_panels::{Rig, TestBackend, isolated};
        isolated("udev::tests::an_output_configured_to_whole_while_off_does_not_block_a_tile_retry", || {
            let mut rig = Rig::start();
            let (_, [rejected_mode, tile_mode, whole_mode]) = tiled_display();
            let b = rig.attach_sized("DP-2", 2560, 2880);
            let extra = rig.attach("DP-3");
            b.add_mode(whole_mode.into());
            rig.state.backend_data.allow_resolution_change = true;
            rig.state.backend_data.on_mode_commit = Some(fixture_tile_commit);
            let a = smithay::reexports::drm::control::from_u32(1).unwrap();
            let crtc = smithay::reexports::drm::control::from_u32(3).unwrap();
            let mut physical = b.physical_properties();
            physical.serial_number = "DP-1".into();
            let fixture = fixture_tiles(&b);
            {
                let mut before = fixture.borrow_mut();
                let first_modes = [rejected_mode];
                assert_eq!(before.setup.scan_action(ConnectorChange::Connected, a, Some(crtc), &first_modes), Some(ConnectorAction::Connect(crtc)));
                let (output, _, _) = super::prepare_output(&mut before.setup, a, "DP-1".into(), physical.clone(), &first_modes, None, None).unwrap();
                let rejected = super::initialize_and_publish::<TestBackend, (), _>(&mut before.setup, a, &rig.state.display_handle, &mut rig.state.space, &output, || Err("mode rejected"));
                assert_eq!(rejected, Err("mode rejected"));
            }

            let off = olo_protocol::OutputConfig { enabled: Some(false), ..Default::default() };
            rig.state.configure_output("DP-2", off.clone()).unwrap();
            rig.state.configure_output("DP-2", configured_mode(whole_mode.into())).unwrap();
            assert_eq!(b.current_mode(), Some(whole_mode.into()));
            assert!(!rig.state.backend_data.output_on(&b));
            assert!(rig.state.space.output_geometry(&extra).is_some());
            {
                let mut retry = fixture.borrow_mut();
                let modes = [tile_mode];
                assert_eq!(retry.setup.scan_action(ConnectorChange::ModesChanged, a, Some(crtc), &modes), Some(ConnectorAction::Connect(crtc)));
                retry.setup.forget(a);
                if !retry.covered.cover_if_whole_is_live(&fixture_tile_group(&rig.state, None, &b), a) {
                    let (output, _, _) = super::prepare_output(&mut retry.setup, a, "DP-1".into(), physical, &modes, None, None).unwrap();
                    super::initialize_and_publish::<TestBackend, (), ()>(&mut retry.setup, a, &rig.state.display_handle, &mut rig.state.space, &output, || Ok(())).unwrap();
                }
            }
            let tile = rig.state.space.outputs().find(|output| output.name() == "DP-1").cloned().expect("the off whole output must let its sibling retry and publish");
            assert_eq!(tile.current_mode(), Some(tile_mode.into()));

            rig.state.configure_output("DP-2", olo_protocol::OutputConfig { enabled: Some(true), ..Default::default() }).unwrap();
            assert!(rig.state.backend_data.output_on(&b));
            assert!(rig.state.space.output_geometry(&tile).is_none(), "enabling the whole panel must retire its sibling");
            assert!(rig.state.space.output_geometry(&extra).is_some());

            rig.state.configure_output("DP-2", off).unwrap();
            assert!(!rig.state.backend_data.output_on(&b));
            assert!(fixture.borrow_mut().covered.cover_if_whole_is_live(&fixture_tile_group(&rig.state, None, &b), a), "powering off must keep existing coverage");
        });
    }

    #[test]
    fn a_scan_tries_the_top_left_whole_connector_before_its_sibling() {
        let (tiles, [_, _, whole]) = tiled_display();
        let connectors = [1, 2].map(|id| smithay::reexports::drm::control::from_u32(id).unwrap());
        let run = |accept_left| {
            let mut arrivals = [1, 0];
            super::prioritize_whole_tiles(&mut arrivals, |index| Some(tiles[*index]));
            let mut group = std::array::from_fn::<_, 2, _>(|index| super::TileMember { connector: connectors[index], tile: tiles[index], published_mode: None, powered_on: false });
            let mut attempts = Vec::new();
            for index in arrivals {
                if super::covering_tile(&group, connectors[index]).is_some() {
                    continue;
                }
                attempts.push(index);
                if index != 0 || accept_left {
                    group[index].published_mode = Some(whole.into());
                    group[index].powered_on = true;
                }
            }
            (attempts, group.map(|member| member.published_mode.is_some()))
        };
        assert_eq!([run(true), run(false)], [(vec![0], [true, false]), (vec![0, 1], [false, true])]);
    }

    #[test]
    fn mouse_dpi_reads_the_default() {
        assert_eq!(super::mouse_dpi("800@1000"), Some(800));
        assert_eq!(super::mouse_dpi("400 *800 1600@1000"), Some(800));
        assert_eq!(super::mouse_dpi("1600"), Some(1600));
        assert_eq!(super::mouse_dpi(""), None);
    }

    /// Mirrors `LibSeatSessionNotifier`'s two-stage `EventSource`: a
    /// level-triggered fd whose read pushes into a `calloop::channel::Channel`,
    /// which updates the shared `active` flag and calls the session callback.
    struct FakeSeatNotifier {
        read_fd: std::os::fd::OwnedFd,
        tx: smithay::reexports::calloop::channel::Sender<super::SessionEvent>,
        rx: smithay::reexports::calloop::channel::Channel<super::SessionEvent>,
        active: std::sync::Arc<std::sync::atomic::AtomicBool>,
        token: Option<smithay::reexports::calloop::Token>,
    }

    impl FakeSeatNotifier {
        fn inactive() -> (Self, std::os::unix::net::UnixStream, std::sync::Arc<std::sync::atomic::AtomicBool>) {
            let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
            reader.set_nonblocking(true).unwrap();
            writer.set_nonblocking(true).unwrap();
            let (tx, rx) = smithay::reexports::calloop::channel::channel();
            let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let notifier = Self { read_fd: std::os::fd::OwnedFd::from(reader), tx, rx, active: active.clone(), token: None };
            (notifier, writer, active)
        }
    }

    impl smithay::reexports::calloop::EventSource for FakeSeatNotifier {
        type Event = super::SessionEvent;
        type Metadata = ();
        type Ret = ();
        type Error = std::io::Error;

        fn process_events<F>(
            &mut self,
            readiness: smithay::reexports::calloop::Readiness,
            token: smithay::reexports::calloop::Token,
            mut callback: F,
        ) -> std::io::Result<smithay::reexports::calloop::PostAction>
        where
            F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
        {
            use std::os::fd::AsFd as _;
            if Some(token) == self.token {
                let mut byte = [0u8; 1];
                match smithay::reexports::rustix::io::read(self.read_fd.as_fd(), &mut byte) {
                    Ok(1) => match byte[0] {
                        b'A' => {
                            let _ = self.tx.send(super::SessionEvent::ActivateSession);
                        }
                        b'P' => {
                            let _ = self.tx.send(super::SessionEvent::PauseSession);
                        }
                        other => panic!("unexpected fake seat byte: {other}"),
                    },
                    Ok(_) => {}
                    Err(e) if e == smithay::reexports::rustix::io::Errno::AGAIN => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let active = &self.active;
            self.rx
                .process_events(readiness, token, |event, _| {
                    if let smithay::reexports::calloop::channel::Event::Msg(ev) = event {
                        match ev {
                            super::SessionEvent::ActivateSession => {
                                active.store(true, std::sync::atomic::Ordering::SeqCst);
                                callback(super::SessionEvent::ActivateSession, &mut ());
                            }
                            super::SessionEvent::PauseSession => {
                                active.store(false, std::sync::atomic::Ordering::SeqCst);
                                callback(super::SessionEvent::PauseSession, &mut ());
                            }
                        }
                    }
                })
                .map_err(|e| std::io::Error::other(e.to_string()))
        }

        fn register(&mut self, poll: &mut smithay::reexports::calloop::Poll, factory: &mut smithay::reexports::calloop::TokenFactory) -> smithay::reexports::calloop::Result<()> {
            use std::os::fd::AsFd as _;
            self.rx.register(poll, factory)?;
            let token = factory.token();
            self.token = Some(token);
            unsafe { poll.register(self.read_fd.as_fd(), smithay::reexports::calloop::Interest::READ, smithay::reexports::calloop::Mode::Level, token) }
        }

        fn reregister(&mut self, poll: &mut smithay::reexports::calloop::Poll, factory: &mut smithay::reexports::calloop::TokenFactory) -> smithay::reexports::calloop::Result<()> {
            use std::os::fd::AsFd as _;
            self.rx.reregister(poll, factory)?;
            let token = factory.token();
            self.token = Some(token);
            poll.reregister(self.read_fd.as_fd(), smithay::reexports::calloop::Interest::READ, smithay::reexports::calloop::Mode::Level, token)
        }

        fn unregister(&mut self, poll: &mut smithay::reexports::calloop::Poll) -> smithay::reexports::calloop::Result<()> {
            use std::os::fd::AsFd as _;
            self.rx.unregister(poll)?;
            self.token = None;
            poll.unregister(self.read_fd.as_fd())
        }
    }

    struct DmabufTestServer {
        display_handle: super::DisplayHandle,
        dmabuf_state: Option<(super::DmabufState, super::DmabufGlobal)>,
    }

    impl smithay::wayland::buffer::BufferHandler for DmabufTestServer {
        fn buffer_destroyed(&mut self, _buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer) {}
    }

    impl super::DmabufHandler for DmabufTestServer {
        fn dmabuf_state(&mut self) -> &mut super::DmabufState {
            &mut self.dmabuf_state.as_mut().unwrap().0
        }
        fn dmabuf_imported(&mut self, _global: &super::DmabufGlobal, _dmabuf: super::Dmabuf, notifier: super::ImportNotifier) {
            notifier.failed();
        }
    }

    smithay::delegate_dispatch2!(DmabufTestServer);

    struct DmabufTestClient {
        dmabuf_global: Option<(u32, u32)>,
        dmabuf_seen_before_sync: bool,
        sync_done: bool,
    }

    impl wayland_client::Dispatch<wayland_client::protocol::wl_registry::WlRegistry, ()> for DmabufTestClient {
        fn event(
            state: &mut Self,
            _proxy: &wayland_client::protocol::wl_registry::WlRegistry,
            event: wayland_client::protocol::wl_registry::Event,
            _: &(),
            _: &wayland_client::Connection,
            _: &wayland_client::QueueHandle<Self>,
        ) {
            if let wayland_client::protocol::wl_registry::Event::Global { name, interface, version } = event
                && interface == "zwp_linux_dmabuf_v1"
            {
                state.dmabuf_global = Some((name, version));
                if !state.sync_done {
                    state.dmabuf_seen_before_sync = true;
                }
            }
        }
    }

    impl wayland_client::Dispatch<wayland_client::protocol::wl_callback::WlCallback, ()> for DmabufTestClient {
        fn event(
            state: &mut Self,
            _proxy: &wayland_client::protocol::wl_callback::WlCallback,
            event: wayland_client::protocol::wl_callback::Event,
            _: &(),
            _: &wayland_client::Connection,
            _: &wayland_client::QueueHandle<Self>,
        ) {
            if matches!(event, wayland_client::protocol::wl_callback::Event::Done { .. }) {
                state.sync_done = true;
            }
        }
    }

    impl wayland_client::Dispatch<wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for DmabufTestClient {
        fn event(
            _state: &mut Self,
            _proxy: &wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
            _event: wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::Event,
            _: &(),
            _: &wayland_client::Connection,
            _: &wayland_client::QueueHandle<Self>,
        ) {
        }
    }

    /// A tranche as a client hears it.
    #[derive(Debug, Default, Clone, PartialEq)]
    struct Tranche {
        device: libc::dev_t,
        flags: u32,
        formats: Vec<smithay::backend::allocator::Format>,
    }

    /// A client asking what it is offered: the device named as the main
    /// one (to version 5), the table, and the tranches in their order.
    #[derive(Default)]
    struct FeedbackClient {
        global: Option<u32>,
        main_device: Option<libc::dev_t>,
        table: Vec<smithay::backend::allocator::Format>,
        pending: Tranche,
        tranches: Vec<Tranche>,
        done: bool,
    }

    impl wayland_client::Dispatch<wayland_client::protocol::wl_registry::WlRegistry, ()> for FeedbackClient {
        fn event(
            state: &mut Self,
            _: &wayland_client::protocol::wl_registry::WlRegistry,
            event: wayland_client::protocol::wl_registry::Event,
            _: &(),
            _: &wayland_client::Connection,
            _: &wayland_client::QueueHandle<Self>,
        ) {
            if let wayland_client::protocol::wl_registry::Event::Global { name, interface, .. } = event
                && interface == "zwp_linux_dmabuf_v1"
            {
                state.global = Some(name);
            }
        }
    }

    wayland_client::delegate_noop!(FeedbackClient: ignore wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);

    impl wayland_client::Dispatch<wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for FeedbackClient {
        fn event(
            state: &mut Self,
            _: &wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
            event: wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::Event,
            _: &(),
            _: &wayland_client::Connection,
            _: &wayland_client::QueueHandle<Self>,
        ) {
            use std::os::unix::fs::FileExt as _;
            use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::Event;
            let device = |bytes: Vec<u8>| libc::dev_t::from_ne_bytes(bytes.try_into().unwrap());
            match event {
                Event::MainDevice { device: named } => state.main_device = Some(device(named)),
                Event::FormatTable { fd, size } => {
                    let mut table = vec![0; size as usize];
                    std::fs::File::from(fd).read_exact_at(&mut table, 0).unwrap();
                    let format = |row: &[u8; 16]| smithay::backend::allocator::Format {
                        code: u32::from_ne_bytes(row[..4].try_into().unwrap()).try_into().unwrap(),
                        modifier: u64::from_ne_bytes(row[8..].try_into().unwrap()).into(),
                    };
                    state.table = table.as_chunks().0.iter().map(format).collect();
                }
                Event::TrancheTargetDevice { device: named } => state.pending.device = device(named),
                Event::TrancheFlags { flags } => state.pending.flags = flags.into(),
                Event::TrancheFormats { indices } => {
                    state.pending.formats = indices.as_chunks().0.iter().map(|&i| state.table[u16::from_ne_bytes(i) as usize]).collect();
                }
                Event::TrancheDone => state.tranches.push(std::mem::take(&mut state.pending)),
                Event::Done => state.done = true,
                _ => {}
            }
        }
    }

    /// What a client of this version of linux-dmabuf hears of `feedback`.
    fn heard(feedback: &smithay::wayland::dmabuf::DmabufFeedback, version: u32) -> FeedbackClient {
        let mut display: super::Display<DmabufTestServer> = super::Display::new().unwrap();
        let mut display_handle = display.handle();
        let mut dmabuf_state = super::DmabufState::new();
        let global = dmabuf_state.create_global_with_default_feedback::<DmabufTestServer>(&display_handle, feedback);
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        display_handle.insert_client(ours, std::sync::Arc::new(crate::state::ClientState::default())).unwrap();
        let mut server = DmabufTestServer { display_handle, dmabuf_state: Some((dmabuf_state, global)) };

        let conn = wayland_client::Connection::from_socket(theirs).unwrap();
        let mut queue = conn.new_event_queue::<FeedbackClient>();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut client = FeedbackClient::default();
        let mut turn = |client: &mut FeedbackClient| {
            conn.flush().unwrap();
            display.dispatch_clients(&mut server).unwrap();
            display.flush_clients().unwrap();
            queue.prepare_read().unwrap().read().unwrap();
            queue.dispatch_pending(client).unwrap();
        };
        turn(&mut client);
        let dmabuf = registry.bind::<wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(client.global.unwrap(), version, &qh, ());
        dmabuf.get_default_feedback(&qh, ());
        turn(&mut client);
        assert!(client.done, "version {version} didn't hear it all");
        client
    }

    const INTEL: libc::dev_t = libc::makedev(226, 128);
    const NVIDIA: libc::dev_t = libc::makedev(226, 129);
    const NVIDIA_CARD: libc::dev_t = libc::makedev(226, 1);

    fn formats(of: &[(super::Fourcc, &[super::Modifier])]) -> super::FormatSet {
        of.iter().flat_map(|&(code, modifiers)| modifiers.iter().map(move |&modifier| smithay::backend::allocator::Format { code, modifier })).collect()
    }

    /// Two GPUs with only linear in common. Intel's has a format with no
    /// layout of its own (`Abgr2101010`), and NVIDIA's one Intel's hasn't
    /// (`Rgb565`).
    fn intel_formats() -> super::FormatSet {
        use super::{Fourcc, Modifier};
        let own = [Modifier::Linear, Modifier::I915_x_tiled, Modifier::I915_y_tiled, Modifier::Invalid];
        formats(&[(Fourcc::Argb8888, &own), (Fourcc::Xrgb8888, &own), (Fourcc::Abgr2101010, &[Modifier::Linear, Modifier::Invalid])])
    }

    fn nvidia_formats() -> super::FormatSet {
        use super::{Fourcc, Modifier};
        let own = [Modifier::Nvidia_16bx2_block_four_gob, Modifier::Linear, Modifier::Invalid];
        formats(&[(Fourcc::Argb8888, &own), (Fourcc::Xrgb8888, &own), (Fourcc::Abgr2101010, &own), (Fourcc::Rgb565, &own)])
    }

    #[test]
    fn a_display_only_adapter_can_precede_its_renderer_at_startup() {
        use crate::test_panels::{Rig, isolated};
        use std::path::Path;

        isolated("udev::tests::a_display_only_adapter_can_precede_its_renderer_at_startup", || {
            let mut rig = Rig::start();
            let adapter = libc::makedev(226, 2);
            let provider = libc::makedev(226, 3);
            let devices = [(adapter, Path::new("card2")), (provider, Path::new("card3"))];
            let mut ready = false;
            super::scan_cards(&mut super::HashSet::new(), devices, devices, false, |id, _| {
                if id == provider {
                    ready = true;
                    return Ok(true);
                }
                if !ready {
                    return Err(super::DeviceAddError::PrimaryGpuMissing);
                }
                rig.attach("DP-1");
                Ok(false)
            });

            // Both cards were already present. No hotplug event is due.
            let mut shot = crate::screenshot::Shot::screen(std::env::temp_dir().join("adapter"));
            shot.output = Some("DP-1".into());
            rig.state.request_screenshot(shot).expect("the USB display should be available at startup");
        });
    }

    #[test]
    fn losing_the_primary_gpu_ends_the_usb_displays_shot_and_keeps_input_elsewhere() {
        use crate::input_handler::touch_input_tests::Window;
        use crate::test_panels::{HEIGHT, Rig, WIDTH, isolated, ready};
        use olo_protocol::{Reply, SyntheticEvent as S};
        use std::{io::BufRead, os::fd::AsRawFd};

        isolated("udev::tests::losing_the_primary_gpu_ends_the_usb_displays_shot_and_keeps_input_elsewhere", || {
            let mut rig = Rig::start();
            let mut app = Window::framed(&mut rig, 0);
            let [independent, primary] = rig.panels.clone();
            let adapter = rig.attach("DP-1");
            let card = libc::makedev(226, 0);
            let dock = libc::makedev(226, 2);
            let mut cards = super::HashMap::from([(card, (Some(INTEL), primary)), (NVIDIA_CARD, (Some(NVIDIA), independent.clone())), (dock, (None, adapter.clone()))]);
            let (conn, peer) = crate::ipc::Conn::test_pair();
            for output in [&adapter, &independent] {
                let mut shot = crate::screenshot::Shot::screen(std::env::temp_dir().join(output.name()));
                shot.output = Some(output.name());
                shot.conn = Some(conn.clone());
                rig.state.request_screenshot(shot).unwrap();
            }
            // The adapter has no renderer. Its next wake would try the
            // primary GPU, while the other display can still draw.
            for (_, (_, output)) in super::take_departing_cards(&mut cards, card, INTEL, |card| (card.0, card.0.is_some()), |_, _| unreachable!()) {
                super::retire_display(&mut rig.state, &output, |data| &mut data.off);
            }
            rig.state.displays_settled();
            assert!(ready(peer.as_raw_fd(), 0), "the adapter's screenshot is still waiting for the missing GPU");
            let line = std::io::BufReader::new(peer).lines().next().unwrap().unwrap();
            assert!(matches!(serde_json::from_str(&line).unwrap(), Reply::Error { message } if message.contains("DP-1")));
            assert_eq!(rig.state.ipc.shots_for(&independent).len(), 1);
            assert!(rig.state.space.output_geometry(&adapter).is_none());
            assert!(rig.state.synthetic_input(S::Move { x: f64::from(WIDTH / 2), y: f64::from(HEIGHT / 2) }));
            for pressed in [true, false] {
                assert!(rig.state.synthetic_input(S::Button { button: 0x110, pressed }));
            }
            app.title(&mut rig, "After removal");
            rig.state.space.refresh();
            crate::state::felt_framed(&mut rig.state.felt, &rig.state.space, &independent);
            crate::state::felt_shown(&mut rig.state.felt, &independent);
            assert_eq!(rig.state.felt.kept().count(), 1, "the independent display missed its click");
        });
    }

    #[test]
    fn losing_the_renderer_owner_reopens_its_adapter_on_the_sibling() {
        check_renderer_transfer("udev::tests::losing_the_renderer_owner_reopens_its_adapter_on_the_sibling", true);
    }

    #[test]
    fn a_failed_renderer_transfer_ends_the_siblings_pending_shot() {
        check_renderer_transfer("udev::tests::a_failed_renderer_transfer_ends_the_siblings_pending_shot", false);
    }

    fn check_renderer_transfer(case: &str, succeeds: bool) {
        use crate::test_panels::{Rig, isolated, ready};
        use std::{io::BufRead, os::fd::AsRawFd, path::Path};

        isolated(case, || {
            let mut rig = Rig::start();
            let [sibling, primary] = rig.panels.clone();
            let old = rig.attach("DP-1");
            let owner = libc::makedev(226, 0);
            let other = libc::makedev(226, 1);
            let adapter = libc::makedev(226, 2);
            let mut cards = super::HashMap::from([(owner, (Some(INTEL), true, primary)), (other, (Some(INTEL), false, sibling.clone())), (adapter, (None, false, old.clone()))]);
            let (conn, peer) = crate::ipc::Conn::test_pair();
            let mut shot = crate::screenshot::Shot::screen(std::env::temp_dir().join("sibling"));
            shot.output = Some(sibling.name());
            shot.conn = Some(conn);
            rig.state.request_screenshot(shot).unwrap();

            let mut waiting = super::HashSet::new();
            let removed = super::take_departing_cards(
                &mut cards,
                owner,
                INTEL,
                |card| (card.0, card.1),
                |_, card| {
                    card.1 = succeeds;
                    succeeds
                },
            );
            for (id, (_, _, output)) in removed {
                super::retire_display(&mut rig.state, &output, |data| &mut data.off);
                if id != owner {
                    waiting.insert(id);
                }
            }
            rig.state.displays_settled();
            assert!(rig.state.space.output_geometry(&old).is_none(), "the old allocator left with the controller");
            rig.detach("DP-1");
            let provided = cards.values().any(|card| card.1);
            super::scan_cards(&mut waiting, [], [(adapter, Path::new("card2"))], provided, |_, _| {
                rig.attach("DP-1");
                Ok(false)
            });
            assert_eq!(rig.state.space.outputs().any(|output| output.name() == "DP-1"), succeeds);
            if succeeds {
                assert_eq!(rig.state.ipc.shots_for(&sibling).len(), 1);
            } else {
                assert!(ready(peer.as_raw_fd(), 0), "the sibling has no renderer left to finish its shot");
                let line = std::io::BufReader::new(peer).lines().next().unwrap().unwrap();
                assert!(matches!(serde_json::from_str(&line).unwrap(), olo_protocol::Reply::Error { message } if message.contains(&sibling.name())));
            }
        });
    }

    #[test]
    fn unplugging_a_card_keeps_its_siblings_render_node_available() {
        use super::{FormatSet, HashMap, Planes};
        let dock = libc::makedev(226, 2);
        let adapter = libc::makedev(226, 3);
        let mut cards = HashMap::from([(dock, (Some(NVIDIA), false)), (NVIDIA_CARD, (Some(NVIDIA), true)), (adapter, (None, false))]);
        let mut registered = HashMap::from([(INTEL, intel_formats()), (NVIDIA, nvidia_formats())]);
        for card in [dock, NVIDIA_CARD] {
            for (_, (removed, _)) in super::take_departing_cards(&mut cards, card, NVIDIA, |source| *source, |_, _| unreachable!()) {
                super::release_renderer(removed, cards.values().map(|source| source.0), |render| {
                    registered.remove(render);
                });
            }
            if card == dock {
                let render = cards[&NVIDIA_CARD].0.unwrap();
                assert!(cards.contains_key(&adapter), "the other controller can still render for this adapter");
                let layouts = registered.get(&render).expect("the remaining controller needs this GPU for its next frame");
                let composer = super::Composer { device: render, formats: layouts.clone(), linear_rows: 1 };
                let planes = Planes { device: NVIDIA_CARD, formats: FormatSet::default() };
                let feedback = super::surface_dmabuf_feedback(INTEL, registered[&INTEL].clone(), Some(composer), planes).unwrap();
                assert_eq!(heard(&feedback.render_feedback, 6).tranches[0].device, NVIDIA);
            }
        }
        assert!(!registered.contains_key(&NVIDIA));
        assert!(registered.contains_key(&INTEL));
    }

    /// What the windows on a display of NVIDIA's are offered, its planes
    /// taking only NVIDIA's own layouts.
    fn on_nvidias_display(linear_rows: u32) -> super::SurfaceDmabufFeedback {
        use super::{Composer, Fourcc, Modifier, Planes};
        let planes = formats(&[(Fourcc::Argb8888, &[Modifier::Nvidia_16bx2_block_four_gob]), (Fourcc::Xrgb8888, &[Modifier::Nvidia_16bx2_block_four_gob])]);
        super::surface_dmabuf_feedback(INTEL, intel_formats(), Some(Composer { device: NVIDIA, formats: nvidia_formats(), linear_rows }), Planes { device: NVIDIA_CARD, formats: planes }).unwrap()
    }

    /// Apps draw with Intel's GPU and the display is on NVIDIA's: they're
    /// offered what Intel's reads, said to be for Intel's, and nothing
    /// before it, whether the window is composed or could go on a plane.
    /// So the first tranche with a format, where Mesa's Vulkan driver
    /// stops, has a layout the app can draw into.
    #[test]
    fn windows_on_another_gpus_display_are_offered_the_primary_gpus_layouts() {
        use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
        let super::SurfaceDmabufFeedback { render_feedback, scanout_feedback } = on_nvidias_display(32);
        for (which, feedback) in [("render", render_feedback), ("scanout", scanout_feedback)] {
            for version in 4..=6 {
                let heard = heard(&feedback, version);
                for code in intel_formats().iter().map(|f| f.code) {
                    let first = heard.tranches.iter().find(|t| t.formats.iter().any(|f| f.code == code)).unwrap();
                    let drawable = |f: &smithay::backend::allocator::Format| f.code == code && f.modifier != super::Modifier::Invalid && intel_formats().contains(f);
                    assert!(first.formats.iter().any(drawable), "{which}, version {version}: Intel's GPU can't draw {code:?} in {first:?}");
                }
                for tranche in &heard.tranches {
                    let read = if tranche.device == INTEL { intel_formats() } else { nvidia_formats() };
                    assert!(tranche.formats.iter().all(|f| read.contains(f)), "{which}, version {version}: a layout the GPU named doesn't read in {tranche:?}");
                }
                // (Version 6 names no main device, and says what each
                // tranche's device is for.)
                let (main_device, flags) = if version < 6 { (Some(INTEL), 0) } else { (None, TrancheFlags::Sampling.bits()) };
                assert_eq!(heard.main_device, main_device, "{which}, version {version}");
                assert_eq!(heard.tranches, [Tranche { device: INTEL, flags, formats: intel_formats().iter().copied().collect() }], "{which}, version {version}");
            }
        }
    }

    /// A display's GPU that reads any linear buffer goes on being offered
    /// first, its planes before it: a buffer both GPUs know is shown with
    /// no copy. Each tranche has the layouts of the GPU it names.
    #[test]
    fn a_gpu_that_reads_any_linear_buffer_has_its_layouts_offered_first() {
        use super::{Fourcc, Modifier};
        use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
        let super::SurfaceDmabufFeedback { render_feedback, scanout_feedback } = on_nvidias_display(1);
        let tiled = formats(&[(Fourcc::Argb8888, &[Modifier::Nvidia_16bx2_block_four_gob])]);
        let offered = |feedback| {
            let argb = |t: Tranche| (t.device, t.flags, t.formats.into_iter().filter(|f| f.code == Fourcc::Argb8888).collect::<Vec<_>>());
            heard(feedback, 6).tranches.into_iter().map(argb).collect::<Vec<_>>()
        };
        let tranche = |device, flags: TrancheFlags, of: super::FormatSet| (device, flags.bits(), of.iter().filter(|f| f.code == Fourcc::Argb8888).copied().collect::<Vec<_>>());
        let intel = tranche(INTEL, TrancheFlags::Sampling, intel_formats());
        assert_eq!(offered(&render_feedback), [tranche(NVIDIA, TrancheFlags::Sampling, nvidia_formats()), intel.clone()]);
        assert_eq!(offered(&scanout_feedback), [tranche(NVIDIA_CARD, TrancheFlags::Scanout, tiled), tranche(NVIDIA, TrancheFlags::Sampling, nvidia_formats()), intel]);
    }

    #[test]
    fn a_secondary_gpu_only_offers_fourccs_the_global_accepts() {
        let feedback = on_nvidias_display(1);
        let global = intel_formats();
        for list in [&feedback.render_feedback, &feedback.scanout_feedback] {
            for tranche in heard(list, 6).tranches {
                for format in tranche.formats {
                    assert!(global.iter().any(|f| f.code == format.code), "advertised {format:?} would disconnect its client");
                }
            }
        }
    }

    /// Nor does the primary GPU's own display change, however long its
    /// driver wants a linear buffer's rows: its planes come first.
    #[test]
    fn the_primary_gpus_own_display_offers_its_planes_first() {
        use super::{Composer, Fourcc, Modifier, Planes};
        let planes = Planes { device: NVIDIA_CARD, formats: formats(&[(Fourcc::Xrgb8888, &[Modifier::Nvidia_16bx2_block_four_gob, Modifier::Linear])]) };
        let composer = Composer { device: NVIDIA, formats: nvidia_formats(), linear_rows: 32 };
        let feedback = super::surface_dmabuf_feedback(NVIDIA, nvidia_formats(), Some(composer), planes).unwrap();
        let scanout = heard(&feedback.scanout_feedback, 6).tranches;
        assert_eq!((scanout[0].device, scanout[0].formats.len()), (NVIDIA_CARD, 2));
        assert_eq!(heard(&feedback.render_feedback, 6).tranches.iter().map(|t| t.device).collect::<Vec<_>>(), [NVIDIA]);
    }

    /// A primary GPU that takes no buffers leaves nothing to offer: no list
    /// at all, not one without a tranche, which the protocol doesn't allow.
    #[test]
    fn a_primary_gpu_that_takes_no_buffers_has_no_list_made() {
        use super::{Composer, FormatSet, Planes};
        for linear_rows in [1, 32] {
            let composer = Composer { device: NVIDIA, formats: nvidia_formats(), linear_rows };
            let planes = Planes { device: NVIDIA_CARD, formats: nvidia_formats() };
            assert!(super::surface_dmabuf_feedback(INTEL, FormatSet::default(), Some(composer), planes).is_none(), "rows of {linear_rows}");
        }
    }

    /// A Wayland client connecting while the compositor waits for seat
    /// activation must see `zwp_linux_dmabuf_v1` during its initial
    /// registry roundtrip (just as Olo's kit binds it once in `Globals::new`).
    /// Waiting on the main event loop after registering the Wayland socket
    /// dispatches `get_registry` + `sync` before DRM creates the global,
    /// causing the client's initial roundtrip to finish without dmabuf.
    #[test]
    fn client_connecting_during_seat_wait_binds_linux_dmabuf() {
        use smithay::reexports::calloop::{Interest, Mode, PostAction, generic::Generic};
        use std::{
            io::Write as _,
            os::unix::net::{UnixListener, UnixStream},
        };

        let scratch = super::test_dir::with_limit("olo-udev-seat-dmabuf-", 107 - "/display.sock".len());
        let sock_path = scratch.path().join("display.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        // Client connects before activation and queues get_registry + sync.
        let client_stream = UnixStream::connect(&sock_path).unwrap();
        let conn = wayland_client::Connection::from_socket(client_stream).unwrap();
        let mut queue = conn.new_event_queue::<DmabufTestClient>();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let _sync = conn.display().sync(&qh, ());
        conn.flush().unwrap();

        let (notifier, mut seat_writer, active) = FakeSeatNotifier::inactive();
        // Pause then Activate so the activation wait must run multiple dispatches.
        seat_writer.write_all(b"PA").unwrap();

        let mut event_loop: super::EventLoop<'static, DmabufTestServer> = super::EventLoop::try_new().unwrap();
        let active_check = active.clone();
        let mut server = match super::start_after_seat_activation(
            &mut event_loop,
            notifier,
            move || active_check.load(std::sync::atomic::Ordering::SeqCst),
            super::Duration::from_secs(10),
            |event_loop| -> Result<DmabufTestServer, ()> {
                let display: super::Display<DmabufTestServer> = super::Display::new().unwrap();
                let display_handle = display.handle();
                event_loop
                    .handle()
                    .insert_source(Generic::new(listener, Interest::READ, Mode::Level), |_, listener, state: &mut DmabufTestServer| {
                        loop {
                            match listener.accept() {
                                Ok((stream, _)) => {
                                    state.display_handle.insert_client(stream, std::sync::Arc::new(crate::state::ClientState::default())).unwrap();
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                Err(e) => return Err(e),
                            }
                        }
                        Ok(PostAction::Continue)
                    })
                    .unwrap();
                event_loop
                    .handle()
                    .insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, state: &mut DmabufTestServer| {
                        unsafe {
                            display.get_mut().dispatch_clients(state).unwrap();
                        }
                        Ok(PostAction::Continue)
                    })
                    .unwrap();
                Ok(DmabufTestServer { display_handle, dmabuf_state: None })
            },
            |_, &mut (), _| {},
            |state| {
                let feedback = super::primary_feedback(INTEL, intel_formats()).and_then(super::build_feedback).unwrap();
                let mut dmabuf_state = super::DmabufState::new();
                let global = dmabuf_state.create_global_with_default_feedback::<DmabufTestServer>(&state.display_handle, &feedback);
                state.dmabuf_state = Some((dmabuf_state, global));
                Ok(())
            },
        ) {
            Ok(server) => server,
            Err(_) => panic!("seat activation startup failed"),
        };

        // Main loop runs once startup finished: accept client, dispatch registry + sync, flush.
        for _ in 0..4 {
            event_loop.dispatch(Some(super::Duration::ZERO), &mut server).unwrap();
            server.display_handle.flush_clients().unwrap();
        }

        let mut client_state = DmabufTestClient { dmabuf_global: None, dmabuf_seen_before_sync: false, sync_done: false };
        for _ in 0..8 {
            if let Some(guard) = queue.prepare_read() {
                let _ = guard.read();
            }
            queue.dispatch_pending(&mut client_state).unwrap();
            if client_state.sync_done {
                break;
            }
        }

        assert!(client_state.sync_done, "initial wl_display.sync must complete");
        assert!(client_state.dmabuf_seen_before_sync, "zwp_linux_dmabuf_v1 must be advertised before the initial sync completes");
        let (name, version) = client_state.dmabuf_global.expect("zwp_linux_dmabuf_v1 global missing");
        assert!(version >= 3, "expected zwp_linux_dmabuf_v1 >= v3, got v{version}");
        let bound = registry.bind::<wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(name, 3, &qh, ());
        assert_eq!(wayland_client::Proxy::version(&bound), 3);
        conn.flush().unwrap();
        for _ in 0..2 {
            event_loop.dispatch(Some(super::Duration::ZERO), &mut server).unwrap();
            server.display_handle.flush_clients().unwrap();
        }
        assert!(conn.protocol_error().is_none(), "binding zwp_linux_dmabuf_v1 produced a protocol error");
    }

    #[test]
    fn one_card_can_wait_for_the_next_activation_while_the_other_wakes() {
        use crate::state::Backend;
        use crate::test_panels::{Rig, isolated};
        use std::io::Write;

        isolated("udev::tests::one_card_can_wait_for_the_next_activation_while_the_other_wakes", || {
            let mut rig = Rig::start();
            let [blocked, other] = rig.panels.clone();
            let mut cards = rig.panels.clone();
            let bad = blocked.clone();
            let (notifier, mut seat, active) = FakeSeatNotifier::inactive();
            let mut first = true;
            rig.state
                .handle
                .insert_source(notifier, move |event, _, state| {
                    if matches!(event, super::SessionEvent::ActivateSession) {
                        let reject = std::mem::take(&mut first);
                        for (_, panel) in super::resumed_cards(cards.iter_mut().enumerate(), |panel| if reject && *panel == bad { Err(super::DrmError::DrmMasterFailed) } else { Ok(()) }) {
                            state.backend_data.wake(Some(std::slice::from_ref(panel)));
                        }
                    }
                })
                .unwrap();

            rig.state.backend_data.woken.clear();
            seat.write_all(b"A").unwrap();
            rig.until("the second display did not resume", |rig| active.load(std::sync::atomic::Ordering::SeqCst) && rig.state.backend_data.woken.contains(&other.name()));
            assert!(!rig.state.backend_data.woken.contains(&blocked.name()));
            assert!(rig.state.space.output_geometry(&blocked).is_some());

            seat.write_all(b"P").unwrap();
            rig.until("the seat did not pause", |_| !active.load(std::sync::atomic::Ordering::SeqCst));
            rig.state.backend_data.woken.clear();
            seat.write_all(b"A").unwrap();
            rig.until("the first display never resumed", |rig| rig.state.backend_data.woken.contains(&blocked.name()));
            assert!(rig.state.backend_data.woken.contains(&other.name()));
        });
    }

    /// An inactive seat that never activates before its deadline gives up
    /// without initializing compositor state or opening DRM devices.
    #[test]
    fn an_inactive_seat_gives_up_at_its_deadline() {
        let (notifier, _writer, active) = FakeSeatNotifier::inactive();
        let mut event_loop: super::EventLoop<'static, ()> = super::EventLoop::try_new().unwrap();
        let mut init_called = false;
        let mut drm_called = false;
        let active_check = active.clone();
        let result = super::start_after_seat_activation(
            &mut event_loop,
            notifier,
            move || active_check.load(std::sync::atomic::Ordering::SeqCst),
            super::Duration::ZERO,
            |_| -> Result<(), ()> {
                init_called = true;
                Ok(())
            },
            |_, &mut (), _| {},
            |_| {
                drm_called = true;
                Ok(())
            },
        );
        assert!(matches!(result, Err(super::SeatStartError::Activation(super::SeatActivationError::TimedOut))));
        assert!(!init_called, "compositor state must not initialize after seat activation times out");
        assert!(!drm_called, "DRM devices must not open after seat activation times out");
    }

    #[test]
    fn a_frame_refused_at_vblank_is_drawn_again() {
        use super::{DrmError, SwapBuffersError, finish_vblank};

        let effects = |error| {
            let calls = std::cell::RefCell::new(Vec::new());
            finish_vblank(error, || calls.borrow_mut().push("reset"), || calls.borrow_mut().push("schedule"));
            calls.into_inner()
        };

        // Smithay keeps two fields of its DRM access error private. Supply
        // EBUSY directly and exercise the DRM conversion with the other errors.
        let busy = SwapBuffersError::TemporaryFailure(Box::new(std::io::Error::from_raw_os_error(libc::EBUSY)));
        assert_eq!(effects(Some(busy)), ["reset", "schedule"]);
        assert_eq!(effects(Some(DrmError::DrmMasterFailed.into())), ["reset", "schedule"]);
        assert!(effects(Some(DrmError::DeviceInactive.into())).is_empty());
        assert_eq!(effects(Some(SwapBuffersError::AlreadySwapped)), ["schedule"]);
        assert_eq!(effects(None), ["schedule"]);
    }

    /// This computer's GPUs: which app_server leaves asleep
    /// (`cargo test -p app_server left_asleep -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn left_asleep_here() {
        for e in std::fs::read_dir("/sys/class/drm").unwrap().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("card") && !n.contains('-') {
                let path = std::path::Path::new("/dev/dri").join(&n);
                eprintln!("{n}: left asleep {}", super::left_asleep(&path));
            }
        }
    }
}
