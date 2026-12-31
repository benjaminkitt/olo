//! A window's frame callbacks and preferred scale come from its primary
//! display. A display switched off draws nothing, so a window that moved
//! off it must take the display now drawing it as its primary; kept on
//! the dark one, its callbacks came only from the once-a-second fallback,
//! and every key took up to a second to show (found on a laptop with a
//! monitor switched off in Preferences, 2026-12-14). The preferred scale
//! is the same choice, told as an event, so the test reads that.

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

mod headless;
use headless::{Server, pump_until};

use std::os::{
    fd::{AsFd, AsRawFd},
    unix::{fs::FileExt, net::UnixStream},
};

use olo_protocol::{Event, EventKind, Frame, ImageFormat, Mode, OutputConfig, Reply, Request, SyntheticEvent, WindowId};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface},
};
use wayland_protocols::ext::{
    image_capture_source::v1::client::{ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source, ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 as Sources},
    image_copy_capture::v1::client::{
        ext_image_copy_capture_cursor_session_v1 as cursor, ext_image_copy_capture_frame_v1 as frame, ext_image_copy_capture_manager_v1 as copy, ext_image_copy_capture_session_v1 as session,
    },
};
use wayland_protocols::wp::fractional_scale::v1::client::{wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, wp_fractional_scale_v1};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod fitted {
    use wayland_client::{self, protocol::*};
    use wayland_protocols::ext::image_capture_source::v1::client::*;
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        use wayland_protocols::ext::image_capture_source::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("../capture/protocols/olo-image-capture-source-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../capture/protocols/olo-image-capture-source-v1.xml");
}
use fitted::olo_image_capture_source_manager_v1::OloImageCaptureSourceManagerV1 as FittedSources;

impl Server {
    fn configure(&self, name: &str, config: OutputConfig) {
        self.ask(Request::ConfigureOutput { mode_preview: None, name: name.into(), config });
    }

    fn screenshot(&self, name: &str, pointer: bool) -> Vec<u8> {
        let path = self.dir.path().join("screenshot.rgba");
        self.ask(Request::Screenshot { path: path.to_string_lossy().into_owned(), output: Some(name.into()), window: None, border: true, pointer, format: ImageFormat::Rgba, as_shown: false });
        std::fs::read(path).unwrap()
    }

    fn record(&self, name: &str) -> image::RgbaImage {
        use rustix::fs::inotify;
        let path = self.dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        let watch = inotify::init(inotify::CreateFlags::CLOEXEC).unwrap();
        inotify::add_watch(&watch, &path, inotify::WatchFlags::CLOSE_WRITE).unwrap();
        self.ask(Request::Record { path: path.to_string_lossy().into_owned(), frames: 1, output: Some(name.into()) });
        // Record replies as it starts. Read the PNG once its writer closes it.
        let mut fd = libc::pollfd { fd: watch.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let left = self.deadline.saturating_duration_since(std::time::Instant::now());
        // SAFETY: the watch stays open and fd describes one descriptor.
        assert_eq!(unsafe { libc::poll(&mut fd, 1, left.as_millis() as i32) }, 1, "waiting for {name}'s recording");
        let frame = std::fs::read_dir(path).unwrap().next().unwrap().unwrap().path();
        image::open(frame).unwrap().into_rgba8()
    }
}

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    scales: Option<WpFractionalScaleManagerV1>,
    configured: bool,
    /// The preferred scale last told, in 120ths.
    preferred: Option<u32>,
    synced: usize,
    seat: Option<wl_seat::WlSeat>,
    outputs: Vec<(String, wl_output::WlOutput)>,
    sources: Option<Sources>,
    fitted: Option<FittedSources>,
    copier: Option<copy::ExtImageCopyCaptureManagerV1>,
    size: Option<(i32, i32)>,
    captured: Option<bool>,
    stopped: bool,
    cursor: Cursor,
}

#[derive(Default)]
struct Cursor {
    position: Option<(i32, i32)>,
    hotspot: (i32, i32),
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_subcompositor" => c.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" => c.seat = Some(registry.bind(name, 1, qh, ())),
                "wl_output" => {
                    let _: wl_output::WlOutput = registry.bind(name, 4, qh, ());
                }
                "ext_output_image_capture_source_manager_v1" => c.sources = Some(registry.bind(name, 1, qh, ())),
                "olo_image_capture_source_manager_v1" => c.fitted = Some(registry.bind(name, 1, qh, ())),
                "ext_image_copy_capture_manager_v1" => c.copier = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => c.wm = Some(registry.bind(name, 1, qh, ())),
                "wp_fractional_scale_manager_v1" => c.scales = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Client {
    fn event(c: &mut Self, output: &wl_output::WlOutput, event: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = event {
            c.outputs.push((name, output.clone()));
        }
    }
}

impl Dispatch<session::ExtImageCopyCaptureSessionV1, ()> for Client {
    fn event(c: &mut Self, _: &session::ExtImageCopyCaptureSessionV1, event: session::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            session::Event::BufferSize { width, height } => c.size = Some((width as i32, height as i32)),
            session::Event::Stopped => c.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<frame::ExtImageCopyCaptureFrameV1, ()> for Client {
    fn event(c: &mut Self, _: &frame::ExtImageCopyCaptureFrameV1, event: frame::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            frame::Event::Ready => c.captured = Some(true),
            frame::Event::Failed { .. } => c.captured = Some(false),
            _ => {}
        }
    }
}

impl Dispatch<cursor::ExtImageCopyCaptureCursorSessionV1, ()> for Client {
    fn event(c: &mut Self, _: &cursor::ExtImageCopyCaptureCursorSessionV1, event: cursor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            cursor::Event::Position { x, y } => c.cursor.position = Some((x, y)),
            cursor::Event::Hotspot { x, y } => c.cursor.hotspot = (x, y),
            cursor::Event::Leave => c.cursor.position = None,
            _ => {}
        }
    }
}

delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ignore wl_pointer::WlPointer);
delegate_noop!(Client: ignore Source);
delegate_noop!(Client: ignore Sources);
delegate_noop!(Client: ignore FittedSources);
delegate_noop!(Client: ignore copy::ExtImageCopyCaptureManagerV1);

enum Share<'a> {
    Screen,
    WithCursor,
    Fitted(u32, u32),
    CompareFitted,
    Cursor,
    CursorUntilRemoved(&'a dyn Fn()),
    ResumeAsMirror(&'a str),
    RetryAfterBindFailure,
}

fn share(server: &Server, name: &str, what: Share<'_>) -> (image::RgbaImage, Cursor) {
    let conn = Connection::from_socket(UnixStream::connect(&server.wayland).unwrap()).unwrap();
    let mut queue = conn.new_event_queue::<Client>();
    let qh = queue.handle();
    let mut client = Client::default();
    let mut sync = |client: &mut Client| {
        let before = client.synced;
        conn.display().sync(&qh, ());
        pump_until(server.deadline, &mut queue, client, "Wayland round trip", |c| c.synced > before);
    };
    conn.display().get_registry(&qh, ());
    sync(&mut client);
    sync(&mut client);
    let (_, output) = client.outputs.iter().find(|(n, _)| n == name).unwrap();
    let source = client.sources.as_ref().unwrap().create_source(output, &qh, ());
    let source = match what {
        Share::Fitted(w, h) => client.fitted.as_ref().unwrap().create_fitted_source(&source, w, h, &qh, ()),
        _ => source,
    };
    let copier = client.copier.as_ref().unwrap();
    let session = if matches!(what, Share::Cursor | Share::CursorUntilRemoved(_)) {
        let pointer = client.seat.as_ref().unwrap().get_pointer(&qh, ());
        copier.create_pointer_cursor_session(&source, &pointer, &qh, ()).get_capture_session(&qh, ())
    } else {
        let options = if matches!(what, Share::WithCursor) { copy::Options::PaintCursors } else { copy::Options::empty() };
        copier.create_session(&source, options, &qh, ())
    };
    sync(&mut client);
    let (w, h) = client.size.expect("the share's size");
    let allocate = || {
        let file = tempfile::tempfile_in(server.dir.path()).unwrap();
        file.set_len((w * h * 4) as u64).unwrap();
        let pool = client.shm.as_ref().unwrap().create_pool(file.as_fd(), w * h * 4, &qh, ());
        (file, pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ()))
    };
    let (file, buffer) = allocate();
    let fitted = matches!(what, Share::CompareFitted).then(|| {
        let second = client.fitted.as_ref().unwrap().create_fitted_source(&source, w as u32, h as u32, &qh, ());
        (client.copier.as_ref().unwrap().create_session(&second, copy::Options::empty(), &qh, ()), allocate())
    });
    sync(&mut client);
    let mut draw = || {
        let frame = session.create_frame(&qh, ());
        frame.attach_buffer(&buffer);
        frame.damage_buffer(0, 0, w, h);
        frame.capture();
        // Send both in one flush. The size limit makes this a different
        // picture key even though both pictures should be identical.
        if let Some((second, (_, buffer))) = &fitted {
            let next = second.create_frame(&qh, ());
            next.attach_buffer(buffer);
            next.capture();
        }
        // The first sync reaches the server with the request. A new
        // session's first frame is due before the next turn.
        sync(&mut client);
        sync(&mut client);
        if let Share::ResumeAsMirror(source) = what {
            assert_eq!((client.captured, client.stopped), (None, false), "the share should wait while {name} is off");
            server.configure(name, OutputConfig { enabled: Some(true), mirror: Some(source.into()), ..Default::default() });
            sync(&mut client);
            sync(&mut client);
        }
        frame.destroy();
        client.captured.take()
    };
    if matches!(what, Share::RetryAfterBindFailure) {
        assert_eq!(server.with_memory_limit(24, &mut draw), Some(false));
    }
    assert_eq!(draw(), Some(true), "no frame from {name}");
    if let Share::CursorUntilRemoved(remove) = what {
        let next = session.create_frame(&qh, ());
        next.attach_buffer(&buffer);
        next.capture();
        sync(&mut client);
        sync(&mut client);
        assert_eq!(client.captured, None, "the cursor picture has not changed");
        remove();
        sync(&mut client);
        assert_eq!((client.stopped, client.captured), (true, Some(false)), "the cursor share still waits for {name}");
    }
    let mut pixels = image::RgbaImage::new(w as u32, h as u32);
    file.read_exact_at(&mut pixels, 0).unwrap();
    if let Some((_, (copy, _))) = fitted {
        let mut other = vec![0; pixels.len()];
        copy.read_exact_at(&mut other, 0).unwrap();
        assert!(other == *pixels.as_raw(), "one share missed the overlay");
    }
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    (pixels, client.cursor)
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
    fn event(c: &mut Self, xdg: &xdg_surface::XdgSurface, event: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            c.configured = true;
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for Client {
    fn event(c: &mut Self, _: &wp_fractional_scale_v1::WpFractionalScaleV1, event: wp_fractional_scale_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            c.preferred = Some(scale);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, event: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            c.synced += 1;
        }
    }
}

delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Client: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Client: ignore wl_region::WlRegion);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore WpFractionalScaleManagerV1);

struct Window<Draw> {
    conn: Connection,
    queue: EventQueue<Client>,
    client: Client,
    id: WindowId,
    surface: wl_surface::WlSurface,
    draw: Draw,
}

fn open_window(server: &Server, (w, h): (i32, i32)) -> Window<impl Fn()> {
    let conn = Connection::from_socket(UnixStream::connect(&server.wayland).expect("connect")).expect("wayland connection");
    let mut queue = conn.new_event_queue::<Client>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut client = Client::default();
    let _sync = conn.display().sync(&qh, ());
    pump_until(server.deadline, &mut queue, &mut client, "the registry", |c| c.synced == 1);
    assert!(client.scales.is_some(), "app_server offers fractional scales");

    let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
    let _scale = client.scales.as_ref().unwrap().get_fractional_scale(&surface, &qh, ());
    let xdg = client.wm.as_ref().unwrap().get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id("olo.test.primary".into());
    surface.commit();
    pump_until(server.deadline, &mut queue, &mut client, "the first configure", |c| c.configured);
    let file = tempfile::tempfile_in(server.dir.path()).unwrap();
    file.set_len((w * h * 4) as u64).unwrap();
    let pool = client.shm.as_ref().unwrap().create_pool(file.as_fd(), w * h * 4, &qh, ());
    let parent = surface.clone();
    let draw = move || {
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
        buffer.destroy();
    };
    draw();

    let before = client.synced;
    let _sync = conn.display().sync(&queue.handle(), ());
    pump_until(server.deadline, &mut queue, &mut client, "the window to map", |c| c.synced > before);
    let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no windows") };
    let id = windows.iter().find(|w| w.app_id == "olo.test.primary").expect("the window").id;
    Window { conn, queue, client, id, surface: parent, draw }
}

/// Two screens, the second at 2×: a window moved to the second is told
/// 2×; the second switched off, the window is on the first, which takes
/// over as its primary display and tells it 1×.
#[test]
#[ignore = "live: moving a window between headless displays"]
fn a_window_off_a_display_switched_off_follows_the_one_drawing_it() {
    let server = Server::with_screens("1280x800,1280x800", &[]);
    // (Headless screens start at 2×.)
    server.configure("HEADLESS-1", OutputConfig { scale: Some(1.0), ..Default::default() });
    server.configure("HEADLESS-2", OutputConfig { scale: Some(2.0), ..Default::default() });
    let Window { conn, mut queue, mut client, id, draw, .. } = open_window(&server, (600, 400));
    server.ask(Request::MoveToWorkspace { id, index: 0, output: Some("HEADLESS-2".into()) });
    let drawn = |client: &mut Client, queue: &mut EventQueue<Client>, want: u32, what: &str| {
        let deadline = server.deadline;
        loop {
            // A sync reply can arrive on every draw without the expected scale.
            assert!(std::time::Instant::now() < deadline, "hit the redraw hang guard waiting for {what}");
            draw();
            let before = client.synced;
            let _sync = conn.display().sync(&queue.handle(), ());
            pump_until(deadline, queue, client, what, |c| c.synced > before || c.preferred == Some(want));
            if client.preferred == Some(want) {
                return;
            }
        }
    };
    drawn(&mut client, &mut queue, 240, "2× on the second display");

    server.configure("HEADLESS-2", OutputConfig { enabled: Some(false), mirror: Some(String::new()), ..Default::default() });
    drawn(&mut client, &mut queue, 120, "1× from the display drawing it, the second switched off");
}

/// The raw screenshot starts with its width and height.
fn rgba_pixels(picture: &[u8]) -> &[[u8; 4]] {
    picture[8..].as_chunks::<4>().0
}

#[test]
#[ignore = "live: Wayland surface geometry on a headless mirror"]
fn a_mirror_follows_the_source_scale_for_the_whole_window() {
    let server = Server::with_screens("1280x800,1280x800,1280x800", &[]);
    server.configure("HEADLESS-2", OutputConfig { mirror: Some("HEADLESS-1".into()), ..Default::default() });
    let window = open_window(&server, (48, 64));
    for (source, mirror) in [(2.0, 1.0), (1.0, 2.0), (2.0, 2.0)] {
        server.configure("HEADLESS-1", OutputConfig { scale: Some(source), ..Default::default() });
        server.configure("HEADLESS-2", OutputConfig { scale: Some(mirror), ..Default::default() });
        server.ask(Request::Place { id: window.id, frame: Frame { x: 41, y: 97, width: 48, height: 64 } });
        let pixels = server.display_picture("HEADLESS-1");
        let black = rgba_pixels(&pixels).iter().filter(|p| **p == [0, 0, 0, 255]).count();
        assert_eq!(black, 48 * 64 * source as usize * source as usize);
        assert!(server.display_picture("HEADLESS-2") == pixels, "mirror at {mirror}× differs from source at {source}×");
        assert!(server.screenshot("HEADLESS-2", false) == pixels, "screenshot at {mirror}× differs from source at {source}×");
    }
    // The same scale and mode can now show a different desktop.
    server.configure("HEADLESS-2", OutputConfig { mirror: Some("HEADLESS-3".into()), ..Default::default() });
    assert!(server.display_picture("HEADLESS-2") == server.display_picture("HEADLESS-3"));
}

#[test]
#[ignore = "live: a mirror of a different workspace"]
fn a_mirror_screenshot_has_the_source_workspace_colour() {
    let server = Server::with_screens("1280x800,1280x800", &[]);
    server.ask(Request::SwitchWorkspace { index: 1, output: Some("HEADLESS-2".into()) });
    let source = server.screenshot("HEADLESS-1", false);
    assert!(server.screenshot("HEADLESS-2", false) != source);
    server.configure("HEADLESS-2", OutputConfig { mirror: Some("HEADLESS-1".into()), ..Default::default() });
    assert!(server.screenshot("HEADLESS-2", false) == source);
}

#[test]
#[ignore = "live: a share requested on a switched-off display"]
fn a_share_waits_for_the_display_to_light_and_shows_its_new_source() {
    let server = Server::with_screens("1280x800,1280x800", &[]);
    server.ask(Request::SwitchWorkspace { index: 1, output: Some("HEADLESS-2".into()) });
    let source = server.screenshot("HEADLESS-1", false);
    assert!(server.screenshot("HEADLESS-2", false) != source);
    server.configure("HEADLESS-2", OutputConfig { enabled: Some(false), ..Default::default() });
    let first = share(&server, "HEADLESS-2", Share::ResumeAsMirror("HEADLESS-1")).0;
    assert!(first.as_raw() == &source[8..], "the first frame must show the mirror source");
}

#[test]
#[ignore = "live: shared frames on a mirror with another scale and workspace"]
fn sharing_a_mirror_uses_the_source_workspace_and_scale() {
    let server = Server::with_screens("1280x800,1280x800", &[]);
    let window = open_window(&server, (48, 64));
    server.ask(Request::SwitchWorkspace { index: 1, output: Some("HEADLESS-2".into()) });
    server.configure("HEADLESS-2", OutputConfig { scale: Some(1.0), mirror: Some("HEADLESS-1".into()), ..Default::default() });
    server.ask(Request::Place { id: window.id, frame: Frame { x: 41, y: 97, width: 48, height: 64 } });
    let expected = server.display_picture("HEADLESS-1");
    let mirror = share(&server, "HEADLESS-2", Share::Screen).0;
    assert_eq!(mirror.pixels().filter(|p| p.0 == [0, 0, 0, 255]).count(), 96 * 128);
    assert!(mirror.as_raw() == &expected[8..]);
    assert!(server.record("HEADLESS-2").as_raw() == &expected[8..]);
}

#[test]
#[ignore = "live: two simultaneous captures of the same overlay"]
fn both_shares_of_a_mirror_include_the_window_ring() {
    let server = Server::with_screens("1280x800,1280x800", &[]);
    let window = open_window(&server, (48, 64));
    server.configure("HEADLESS-2", OutputConfig { mirror: Some("HEADLESS-1".into()), ..Default::default() });
    server.ask(Request::Place { id: window.id, frame: Frame { x: 41, y: 97, width: 48, height: 64 } });
    server.ask(Request::SharedWindows { ids: vec![window.id] });
    let (image, _) = share(&server, "HEADLESS-2", Share::CompareFitted);
    assert!(image.pixels().any(|p| p[0] > 220 && p[1] < 90 && p[2] < 80), "the red ring is missing");
}

#[test]
#[ignore = "live: a cursor session on a letterboxed mirror"]
fn a_mirror_shares_the_fitted_cursor() {
    let server = Server::with_screens("1280x800,1280x800,800x800", &[]);
    server.configure("HEADLESS-3", OutputConfig { scale: Some(1.0), mirror: Some("HEADLESS-2".into()), ..Default::default() });
    server.ask(Request::Synthetic { events: vec![SyntheticEvent::Move { x: 640.0 + 160.0, y: 120.0 }] });
    let (cursor, info) = share(&server, "HEADLESS-3", Share::Cursor);
    assert_eq!(info.position, Some((200, 300)));
    assert_eq!(cursor.dimensions(), (40, 40));
    assert!(cursor.pixels().any(|p| p[3] != 0));
}

#[test]
#[ignore = "live: a fractional scale on a same-size mirror"]
fn a_fractional_source_keeps_its_pixels_on_a_same_size_mirror() {
    let server = Server::with_screens("1280x800,1280x800", &[]);
    server.configure("HEADLESS-2", OutputConfig { scale: Some(1.0), mirror: Some("HEADLESS-1".into()), ..Default::default() });
    let window = open_window(&server, (48, 64));
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        server.configure("HEADLESS-1", OutputConfig { scale: Some(scale), ..Default::default() });
        server.ask(Request::Place { id: window.id, frame: Frame { x: 541, y: 309, width: 48, height: 64 } });
        let source = server.display_picture("HEADLESS-1");
        assert!(rgba_pixels(&source).contains(&[0, 0, 0, 255]));
        assert!(server.display_picture("HEADLESS-2") == source, "the mirror shifted at {scale}x");
        assert!(share(&server, "HEADLESS-2", Share::Screen).0.as_raw() == &source[8..], "the share shifted at {scale}x");
    }
}

#[test]
#[ignore = "live: the cursor hotspot on a rotated mirror"]
fn the_mirrors_cursor_position_matches_its_embedded_hotspot() {
    let server = Server::with_screens("1200x900,2400x1800", &[]);
    server.configure("HEADLESS-1", OutputConfig { scale: Some(1.5), rotation: Some(90), ..Default::default() });
    server.configure("HEADLESS-2", OutputConfig { scale: Some(1.0), rotation: Some(90), mirror: Some("HEADLESS-1".into()), ..Default::default() });
    server.ask(Request::Synthetic { events: vec![SyntheticEvent::Move { x: 101.0, y: 201.0 }] });
    let (cursor, info) = share(&server, "HEADLESS-2", Share::Cursor);
    let plain = share(&server, "HEADLESS-2", Share::Screen).0;
    let embedded = share(&server, "HEADLESS-2", Share::WithCursor).0;
    // The corner of the visible ink can be inside the cursor buffer.
    fn corner(ink: impl Iterator<Item = (u32, u32)>) -> (i32, i32) {
        let (x, y) = ink.reduce(|(left, top), (x, y)| (left.min(x), top.min(y))).unwrap();
        (x as i32, y as i32)
    }
    let (cx, cy) = corner(cursor.enumerate_pixels().filter_map(|(x, y, p)| (p[3] != 0).then_some((x, y))));
    let (x, y) = corner(embedded.enumerate_pixels().filter_map(|(x, y, p)| (p != plain.get_pixel(x, y)).then_some((x, y))));
    assert_eq!(info.position, Some((x - cx + info.hotspot.0, y - cy + info.hotspot.1)));
}

#[test]
#[ignore = "live: cursor and window edges on a letterboxed mirror"]
fn a_mirror_keeps_windows_and_the_cursor_inside_the_picture() {
    let server = Server::with_screens("1280x800,800x800", &[]);
    server.configure("HEADLESS-1", OutputConfig { scale: Some(1.0), ..Default::default() });
    server.configure("HEADLESS-2", OutputConfig { scale: Some(1.0), mirror: Some("HEADLESS-1".into()), ..Default::default() });
    // The desktop fills rows 150 through 649. Both the window and the
    // pointer extend below the last row on the source.
    server.ask(Request::Synthetic { events: vec![SyntheticEvent::Move { x: 410.0, y: 798.0 }] });
    let plain = share(&server, "HEADLESS-2", Share::Screen).0;
    let pointer = share(&server, "HEADLESS-2", Share::WithCursor).0;
    let window = open_window(&server, (128, 96));
    server.ask(Request::Place { id: window.id, frame: Frame { x: 300, y: 774, width: 128, height: 96 } });
    let edge = server.display_picture("HEADLESS-2");
    let spill = |pixels: &[u8]| {
        assert!(pixels != plain.as_raw());
        let picture = pixels.as_chunks::<4>().0;
        picture.iter().zip(plain.pixels()).enumerate().filter(|(i, (p, q))| !(150..650).contains(&(i / 800)) && **p != q.0).count()
    };
    assert_eq!((spill(&edge[8..]), spill(pointer.as_raw())), (0, 0));
    server.ask(Request::Place { id: window.id, frame: Frame { x: 300, y: 150, width: 128, height: 96 } });
    let moved = server.display_picture("HEADLESS-2");
    assert!(moved[8 + 600 * 800 * 4..] == plain.as_raw()[600 * 800 * 4..]);
}

#[test]
#[ignore = "live: the even-sized buffer of a fitted source"]
fn a_fitted_share_keeps_its_side_margins_clear() {
    let server = Server::with_screens("1280x800", &[]);
    server.configure("HEADLESS-1", OutputConfig { scale: Some(1.0), ..Default::default() });
    let window = open_window(&server, (128, 96));
    server.ask(Request::Place { id: window.id, frame: Frame { x: 1250, y: 218, width: 128, height: 96 } });
    let picture = share(&server, "HEADLESS-1", Share::Fitted(802, 802)).0;
    // The source fits in the middle 800 columns of an even-sized frame.
    assert_eq!(picture.dimensions(), (802, 500));
    assert!((0..500).any(|y| picture.get_pixel(800, y).0 == [0, 0, 0, 255]));
    assert!((0..500).all(|y| picture.get_pixel(0, y) == picture.get_pixel(801, y)));
}

#[test]
#[ignore = "live: a screenshot of an unscaled mirror with padding"]
fn an_unscaled_mirror_clips_the_screenshot_pointer() {
    let server = Server::with_screens("1280x800,1280x1280", &[]);
    server.configure("HEADLESS-1", OutputConfig { scale: Some(1.0), ..Default::default() });
    server.configure("HEADLESS-2", OutputConfig { scale: Some(1.0), mirror: Some("HEADLESS-1".into()), ..Default::default() });
    server.ask(Request::Synthetic { events: vec![SyntheticEvent::Move { x: 410.0, y: 792.0 }] });
    let plain = server.screenshot("HEADLESS-2", false);
    let pointer = server.screenshot("HEADLESS-2", true);
    assert!(plain != pointer);
    let bottom = 8 + 1040 * 1280 * 4;
    assert!(plain[bottom..] == pointer[bottom..], "the pointer reached the bottom margin");
}

#[test]
#[ignore = "live: recovery after a failed offscreen allocation"]
fn the_same_size_screenshot_recovers_when_memory_returns() {
    let server = Server::with_screens("4096x3072", &[("MALLOC_ARENA_MAX", "1")]);
    let path = server.dir.path().join("shot.rgba");
    let shot =
        Request::Screenshot { path: path.to_string_lossy().into_owned(), output: Some("HEADLESS-1".into()), window: None, border: true, pointer: false, format: ImageFormat::Rgba, as_shown: false };
    // A new offscreen texture needs 48 MiB.
    let answer = server.with_memory_limit(24, || server.ipc().request(&shot));
    assert!(matches!(answer, Err(olo_protocol::ClientError::Server(_))), "answered {answer:?}");
    server.ask(shot);
    assert_eq!(std::fs::metadata(path).unwrap().len(), 8 + 4096 * 3072 * 4);
}

#[test]
#[ignore = "live: a shared-memory capture retries after a failed bind"]
fn a_share_recovers_when_memory_returns() {
    let server = Server::with_screens("4096x3072", &[("MALLOC_ARENA_MAX", "1")]);
    let (frame, _) = share(&server, "HEADLESS-1", Share::RetryAfterBindFailure);
    assert_eq!(frame.dimensions(), (4096, 3072));
    assert!(frame.as_raw() == &server.display_picture("HEADLESS-1")[8..]);
}

#[test]
#[ignore = "live: rotating HDR with room for one float buffer"]
fn rotating_hdr_needs_only_one_float_buffer() {
    let server = Server::with_screens("3072x2048", &[("OLO_HEADLESS_COLOR", "p3-hdr"), ("MALLOC_ARENA_MAX", "1")]);
    let rotate = |rotation| {
        server.configure("HEADLESS-1", OutputConfig { rotation: Some(rotation), hdr: Some(true), ..Default::default() });
        let mut ipc = server.ipc();
        let watch = Request::Timings { quiet: true };
        ipc.request(&watch).unwrap();
        loop {
            assert!(std::time::Instant::now() < server.deadline, "waiting for the HDR frame");
            let Reply::Timings { timings } = ipc.request(&watch).unwrap() else { panic!("no frame counts") };
            if timings.phases.iter().any(|p| p.name == "pre_repaint" && p.count > 0) {
                break;
            }
        }
    };
    rotate(0);
    // The float texture takes 48 MiB in either orientation.
    server.with_memory_limit(24, || rotate(90));
    let log = std::fs::read_to_string(server.dir.path().join("app_server.log")).unwrap();
    assert!(!log.contains("no float buffer for HDR"));
}

#[test]
#[ignore = "live: the pointer on a letterboxed headless mirror"]
fn a_mirror_screenshot_fits_the_pointer_along_with_the_scene() {
    let server = Server::with_screens("1280x800,1280x800,800x800", &[("OLO_HEADLESS_RESIZE", "1")]);
    server.configure("HEADLESS-3", OutputConfig { scale: Some(1.0), mirror: Some("HEADLESS-2".into()), ..Default::default() });
    let move_to = |x| server.ask(Request::Synthetic { events: vec![SyntheticEvent::Move { x, y: 120.0 }] });
    let plain = server.screenshot("HEADLESS-3", false);
    move_to(160.0);
    assert!(server.screenshot("HEADLESS-3", true) == plain, "the pointer is on another display");

    // The second display starts at x=640. Its 640×400 points fit into
    // 800×500 pixels, with 150 pixels above and below.
    move_to(640.0 + 160.0);
    let cursor = server.screenshot("HEADLESS-3", true);
    assert_eq!(cursor.len(), 8 + 800 * 800 * 4);
    let mut changed = 0;
    for (i, (a, b)) in rgba_pixels(&plain).iter().zip(rgba_pixels(&cursor)).enumerate() {
        if a != b {
            let (x, y) = (i % 800, i / 800);
            assert!((190..233).contains(&x) && (290..333).contains(&y), "pointer pixel at ({x}, {y})");
            changed += 1;
        }
    }
    assert!(changed > 0, "the mirror dropped the pointer");

    server.ask(Request::Synthetic { events: vec![SyntheticEvent::Move { x: 640.0 + 320.0, y: 200.0 }] });
    server.ask(Request::Countdown { n: 3 });
    let covered = server.screenshot("HEADLESS-3", false);
    let above = server.screenshot("HEADLESS-3", true);
    assert!(rgba_pixels(&covered).iter().zip(rgba_pixels(&above)).zip(rgba_pixels(&plain)).any(|((a, b), p)| a != p && a != b), "the countdown covered the cursor");
    server.ask(Request::Countdown { n: 0 });

    let mode = Some(Mode { width: 1280, height: 800, refresh: 60_000 });
    server.configure("HEADLESS-3", OutputConfig { mode, ..Default::default() });
    assert!(server.screenshot("HEADLESS-3", true) == server.screenshot("HEADLESS-2", true), "the full-size copy changed the cursor");
}

#[test]
#[ignore = "live: rotating an HDR screen with a Wayland window"]
fn a_rotated_hdr_frame_reaches_the_far_edge() {
    let server = Server::start_with(&[("OLO_HEADLESS_COLOR", "p3-hdr")]);
    server.configure("HEADLESS-1", OutputConfig { hdr: Some(true), scale: Some(1.0), ..Default::default() });
    let plain = server.display_picture("HEADLESS-1");
    let background = rgba_pixels(&plain)[0];
    let window = open_window(&server, (48, 64));
    for rotation in [90, 180, 270, 0] {
        server.configure("HEADLESS-1", OutputConfig { rotation: Some(rotation), ..Default::default() });
        let y = if rotation % 180 == 0 { 97 } else { 1007 };
        let place = |x| {
            server.ask(Request::Place { id: window.id, frame: Frame { x, y, width: 48, height: 64 } });
            let frame = server.display_picture("HEADLESS-1");
            assert_eq!(frame.len(), plain.len());
            let changed = rgba_pixels(&frame).iter().filter(|p| **p != background).count();
            assert_eq!(changed, 48 * 64, "window pixels at {rotation} degrees");
            frame
        };
        // Moving the window changes only two rectangles after the turn.
        let before = place(41);
        let after = place(157);
        assert!(rgba_pixels(&before).iter().zip(rgba_pixels(&after)).all(|(a, b)| *a == background || *b == background), "stale pixels at {rotation} degrees");
    }
}

#[test]
#[ignore = "live: changing the scale of an HDR screen"]
fn an_hdr_window_follows_scale_changes_at_the_same_mode() {
    let server = Server::start_with(&[("OLO_HEADLESS_COLOR", "p3-hdr")]);
    server.configure("HEADLESS-1", OutputConfig { hdr: Some(true), ..Default::default() });
    let window = open_window(&server, (48, 64));
    for (scale, area) in [(2.0, 96 * 128), (1.0, 48 * 64), (1.5, 72 * 96), (2.0, 96 * 128)] {
        server.configure("HEADLESS-1", OutputConfig { scale: Some(scale), ..Default::default() });
        server.ask(Request::Place { id: window.id, frame: Frame { x: 41, y: 97, width: 48, height: 64 } });
        let frame = server.display_picture("HEADLESS-1");
        let pixels = rgba_pixels(&frame);
        let changed = pixels.iter().filter(|p| **p != pixels[0]).count();
        assert_eq!(changed, area, "window pixels at {scale}×");
    }
}

fn remote_peer(server: &Server) -> UnixStream {
    use olo_protocol::remote_desktop as rd;
    let peer = UnixStream::connect(rd::socket(&server.dir.path().join("r"), "wayland-1")).unwrap();
    peer.set_read_timeout(Some(server.deadline.saturating_duration_since(std::time::Instant::now()))).unwrap();
    peer
}

fn enter(mut peer: &UnixStream, width: u32) {
    use olo_protocol::remote_desktop::{self as rd, Ask, Device, Said, Size};
    use std::io::Write;

    let size = Size { width, height: 900, scale: 1.0 };
    let enter = Ask::Enter { device: Device { name: "Viewer".into(), network: "Test".into() }, size };
    writeln!(peer, "{}", serde_json::to_string(&enter).unwrap()).unwrap();
    for expected in [Said::Entered { size }, Said::Locked { locked: true }] {
        let (line, _) = rd::read_line_with_fd(peer, 4096).unwrap();
        assert_eq!(serde_json::from_slice::<Said>(&line).unwrap(), expected);
    }
}

#[test]
#[ignore = "live: a cursor share with a frame pending when the remote display leaves"]
fn the_next_remote_display_cannot_inherit_a_cursor_share() {
    use olo_protocol::remote_desktop as rd;
    use std::io::Write;

    let me = std::env::current_exe().unwrap();
    let server = Server::start_with(&[("OLO_REMOTE_DESKTOP_TEST_PEER", me.to_str().unwrap())]);
    let peer = remote_peer(&server);
    enter(&peer, 1440);
    share(
        &server,
        rd::OUTPUT,
        Share::CursorUntilRemoved(&|| {
            writeln!(&peer, "{}", serde_json::to_string(&rd::Ask::Leave).unwrap()).unwrap();
            enter(&peer, 1600);
        }),
    );
}

#[test]
#[ignore = "live: a cursor frame pending during unplug"]
fn a_cursor_share_stops_on_unplug() {
    let server = Server::with_screens("1280x800,1280x800", &[]);
    share(
        &server,
        "HEADLESS-2",
        Share::CursorUntilRemoved(&|| {
            server.ask(Request::PlugDisplay { name: "HEADLESS-2".into(), plugged: false });
        }),
    );
}

#[test]
#[ignore = "live: screenshots during a locked Remote Desktop session"]
fn a_remote_display_takes_its_screenshots_while_connected() {
    use olo_protocol::remote_desktop as rd;

    let me = std::env::current_exe().unwrap();
    let server = Server::start_with(&[("OLO_REMOTE_DESKTOP_TEST_PEER", me.to_str().unwrap())]);
    let window = open_window(&server, (48, 64));
    let peer = remote_peer(&server);
    enter(&peer, 1440);

    let screen = server.dir.path().join("remote.rgba");
    let private = server.dir.path().join("window.rgba");
    let mut ipc = server.ipc();
    for (path, window) in [(&screen, None), (&private, Some(window.id))] {
        ipc.send(&Request::Screenshot { path: path.to_string_lossy().into_owned(), output: Some(rd::OUTPUT.into()), window, border: true, pointer: false, format: ImageFormat::Rgba, as_shown: false })
            .unwrap();
    }
    let replies = [ipc.read().unwrap(), ipc.read().unwrap()];
    let signal = server.display_picture(rd::OUTPUT);
    assert!(replies.contains(&Reply::Ok), "{replies:?}");
    assert!(replies.contains(&Reply::Error { message: "the screen is locked".into() }), "{replies:?}");
    assert!(!private.exists());
    assert!(std::fs::read(screen).unwrap() == signal);
    assert!(share(&server, rd::OUTPUT, Share::Screen).0.as_raw() == &signal[8..]);
    assert!(share(&server, rd::OUTPUT, Share::Cursor).0.pixels().any(|p| p[3] != 0));
    assert!(server.record(rd::OUTPUT).as_raw() == &signal[8..]);
    drop(peer);
}

fn watch_painted(server: &Server) -> impl FnMut() -> Vec<String> {
    let mut watch = server.ipc();
    watch.subscribe_to(&[EventKind::Painted]).unwrap();
    // A ping on the same connection marks the end of the events so far.
    move || {
        watch.send(&Request::Ping).unwrap();
        let mut outputs = Vec::new();
        loop {
            match watch.read().unwrap() {
                Reply::Pong { .. } => return outputs,
                Reply::Event { event: Event::Painted { output } } => outputs.push(output),
                other => panic!("unexpected reply {other:?}"),
            }
        }
    }
}

#[test]
#[ignore = "live: Agent Screens watches an independent pointer on a private display"]
fn a_pointer_move_alone_tells_other_clients_to_take_a_picture() {
    let server = Server::start();
    let output = "HEADLESS-1";
    let mut painted = watch_painted(&server);
    let move_to = |x| server.ask(Request::Synthetic { events: vec![SyntheticEvent::Move { x, y: 120.0 }] });
    move_to(100.0);
    let desktop = server.display_picture(output);
    let before = server.screenshot(output, true);
    painted();

    // Reading the display waits for the next frame. Only the screenshot
    // with its pointer should change on this otherwise empty desktop.
    move_to(200.0);
    assert!(server.display_picture(output) == desktop);
    assert!(server.screenshot(output, true) != before);
    assert_eq!(painted(), [output]);
    move_to(200.0);
    server.display_picture(output);
    assert!(painted().is_empty(), "a stationary pointer reported another frame");
}

#[test]
#[ignore = "live: a private display between two Painted subscriptions"]
fn a_new_watcher_sees_the_change_back_to_an_earlier_picture() {
    let server = Server::with_screens("1280x800,1280x800", &[]);
    let output = "HEADLESS-1";
    // At 2× the second display starts at 640. Keep cursor events off
    // the first display so they can't account for its notification.
    server.ask(Request::Synthetic { events: vec![SyntheticEvent::Move { x: 810., y: 120. }] });
    let mut first = server.ipc();
    first.subscribe_to(&[EventKind::Painted]).unwrap();
    let desktop = server.display_picture(output);
    first.subscribe_to(&[]).unwrap();

    let window = open_window(&server, (200, 140));
    server.ask(Request::MoveToWorkspace { id: window.id, output: Some(output.into()), index: 0 });
    assert!(server.display_picture(output) != desktop, "no window on the unwatched display");

    let mut painted = watch_painted(&server);
    server.ask(Request::Minimize { id: window.id });
    assert!(server.display_picture(output) == desktop, "the desktop did not reappear");
    assert_eq!(painted().iter().filter(|name| *name == output).count(), 1);
    server.display_picture(output);
    assert!(!painted().iter().any(|name| name == output), "repeated a still picture");
}

#[test]
#[ignore = "live: a headless display with a Painted subscriber"]
fn window_opacity_reports_each_hint_change_once() {
    let server = Server::start();
    let output = "HEADLESS-1";
    server.configure(output, OutputConfig { scale: Some(1.0), ..Default::default() });
    let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
    settings.tiling.set_app_opacity("olo.test.primary", Some((60, 60)));
    server.ask(Request::SetSettings { settings });
    let mut painted = watch_painted(&server);
    let Window { conn, mut queue, mut client, surface, .. } = open_window(&server, (320, 240));
    let qh = queue.handle();
    let compositor = client.compositor.as_ref().unwrap();
    let page = compositor.create_surface(&qh, ());
    let sub = client.subcompositor.as_ref().unwrap().get_subsurface(&page, &surface, &qh, ());
    sub.set_position(61, 53);
    let (w, h) = (121, 107);
    let region = compositor.create_region(&qh, ());
    region.add(0, 0, w, h);
    let file = tempfile::tempfile_in(server.dir.path()).unwrap();
    file.write_all_at(&0xff000000u32.to_ne_bytes().repeat((w * h) as usize), 0).unwrap();
    let pool = client.shm.as_ref().unwrap().create_pool(file.as_fd(), w * h * 4, &qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ());
    page.attach(Some(&buffer), 0, 0);
    page.damage_buffer(0, 0, w, h);

    // Commit the same black page each time. Only its opaque hint changes.
    let mut commit = |opaque: bool| {
        page.set_opaque_region(opaque.then_some(&region));
        page.commit();
        surface.commit();
        let before = client.synced;
        conn.display().sync(&qh, ());
        pump_until(server.deadline, &mut queue, &mut client, "page commit", |c| c.synced > before);
        server.display_picture(output)
    };
    let covered = commit(true);
    assert!(painted().iter().any(|name| name == output));
    let mut events = Vec::new();
    for opaque in [false, true] {
        let frame = commit(opaque);
        assert_eq!(frame == covered, opaque);
        events.push(painted());
        assert!(server.display_picture(output) == frame);
        assert!(painted().is_empty(), "unchanged frame reported");
    }
    assert_eq!(events, [vec![output], vec![output]]);
}

#[test]
#[ignore = "live: headless mirror and the source's Painted events"]
fn refitting_a_mirror_does_not_report_a_change_on_its_source() {
    let server = Server::with_screens("1280x800,1280x800", &[("OLO_HEADLESS_RESIZE", "1")]);
    server.configure("HEADLESS-2", OutputConfig { mirror: Some("HEADLESS-1".into()), ..Default::default() });
    let mut painted = watch_painted(&server);
    let _window = open_window(&server, (48, 64));
    server.display_picture("HEADLESS-1");
    server.display_picture("HEADLESS-2");
    assert!(painted().iter().any(|name| name == "HEADLESS-1"));
    let mode = Some(Mode { width: 960, height: 600, refresh: 60_000 });
    server.configure("HEADLESS-2", OutputConfig { mode, ..Default::default() });
    server.display_picture("HEADLESS-2");
    assert!(!painted().iter().any(|name| name == "HEADLESS-1"));
}
