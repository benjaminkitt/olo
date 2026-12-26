//! A real Wayland client can pause work while its window is out of sight.
//! The server keeps it drawing for the overview and for live shares.

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

mod headless;
use headless::{Server, pump_until};

use std::{
    fs::File,
    os::{
        fd::AsFd,
        unix::{fs::FileExt, net::UnixStream},
    },
    time::Instant,
};

use olo_protocol::{Event, EventKind, Frame, ImageFormat, OutputConfig, Reply, Request, SyntheticEvent, WindowId};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::toplevel_icon::v1::client::{xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1, xdg_toplevel_icon_v1::XdgToplevelIconV1};

use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{ext_foreign_toplevel_handle_v1 as handle, ext_foreign_toplevel_list_v1 as list},
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as WindowSources, ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 as DisplaySources,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_cursor_session_v1 as cursor, ext_image_copy_capture_frame_v1 as frame, ext_image_copy_capture_manager_v1 as copy, ext_image_copy_capture_session_v1 as session,
    },
};

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod protocol {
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

use protocol::olo_image_capture_source_manager_v1::OloImageCaptureSourceManagerV1 as WorkspaceSources;

impl Server {
    // The tick that publishes the move has already sent any sight
    // changes. A Wayland round trip can now check even a missing event.
    fn move_to(&self, id: WindowId, index: u32) {
        let mut events = self.ipc().into_events_of(&[EventKind::Windows]).unwrap();
        self.ask(Request::MoveToWorkspace { id, index, output: None });
        assert!(events.any(|event| matches!(event.unwrap(), Event::WindowsChanged { windows } if windows.iter().any(|w| w.id == id && w.workspace == index))));
    }

    fn id(&self, app_id: &str) -> WindowId {
        let Reply::Windows { windows } = self.request(&Request::ListWindows) else { panic!("no windows") };
        windows.into_iter().find(|w| w.app_id == app_id).unwrap_or_else(|| panic!("no window {app_id}")).id
    }

    fn scale(&self) -> i32 {
        let Reply::Outputs { outputs } = self.request(&Request::Outputs) else { panic!("no outputs") };
        let scale = outputs.first().expect("a display").scale;
        assert_eq!(scale.fract(), 0.0, "the test draws at a whole scale");
        scale as i32
    }
}

/// Left, top, width and height.
type Rect = (i32, i32, i32, i32);

/// A Wayland connection with one or more toplevels.
#[derive(Default)]
struct Client {
    version: u32,
    output: Option<wl_output::WlOutput>,
    workspaces: Option<WorkspaceSources>,
    windows: Option<WindowSources>,
    displays: Option<DisplaySources>,
    seat: Option<wl_seat::WlSeat>,
    handles: std::collections::HashMap<String, handle::ExtForeignToplevelHandleV1>,
    copier: Option<copy::ExtImageCopyCaptureManagerV1>,
    size: Option<(i32, i32)>,
    ready: bool,
    stopped: bool,
    failed: Option<WEnum<frame::FailureReason>>,
    /// The damage told of the frame asked for last.
    damage: Vec<Rect>,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    icons: Option<XdgToplevelIconManagerV1>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    /// Each window's states as its last configure said them: whether it
    /// is out of sight.
    suspended: Vec<bool>,
    /// The windows that have had a configure.
    configured: Vec<usize>,
    synced: usize,
    drew: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_output" => c.output = Some(registry.bind(name, 1, qh, ())),
                "olo_image_capture_source_manager_v1" => c.workspaces = Some(registry.bind(name, 1, qh, ())),
                "ext_foreign_toplevel_image_capture_source_manager_v1" => c.windows = Some(registry.bind(name, 1, qh, ())),
                "ext_foreign_toplevel_list_v1" => {
                    let _: list::ExtForeignToplevelListV1 = registry.bind(name, 1, qh, ());
                }
                "ext_image_copy_capture_manager_v1" => c.copier = Some(registry.bind(name, 1, qh, ())),
                "xdg_toplevel_icon_manager_v1" => c.icons = Some(registry.bind(name, 1, qh, ())),
                "ext_output_image_capture_source_manager_v1" => c.displays = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" => c.seat = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => {
                    assert!(version >= 6, "app_server offers xdg_wm_base version {version}, without `suspended`");
                    c.wm = Some(registry.bind(name, c.version, qh, ()));
                }
                _ => {}
            }
        }
    }
}

delegate_noop!(Client: ignore wl_output::WlOutput);
delegate_noop!(Client: ignore WorkspaceSources);
delegate_noop!(Client: ignore WindowSources);
delegate_noop!(Client: ignore DisplaySources);
delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ignore wl_pointer::WlPointer);
delegate_noop!(Client: ignore cursor::ExtImageCopyCaptureCursorSessionV1);
delegate_noop!(Client: ignore Source);
delegate_noop!(Client: ignore copy::ExtImageCopyCaptureManagerV1);

impl Dispatch<list::ExtForeignToplevelListV1, ()> for Client {
    fn event(_: &mut Self, _: &list::ExtForeignToplevelListV1, _: list::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}

    wayland_client::event_created_child!(Client, list::ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (handle::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<handle::ExtForeignToplevelHandleV1, ()> for Client {
    fn event(c: &mut Self, h: &handle::ExtForeignToplevelHandleV1, event: handle::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let handle::Event::Identifier { identifier } = event {
            c.handles.insert(identifier, h.clone());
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
            frame::Event::Ready => c.ready = true,
            frame::Event::Failed { reason } => c.failed = Some(reason),
            frame::Event::Damage { x, y, width, height } => c.damage.push((x, y, width, height)),
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, usize> for Client {
    fn event(c: &mut Self, _: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, n: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Configure { states, .. } = event {
            let suspended = states.as_chunks::<4>().0.iter().map(|b| u32::from_ne_bytes(*b)).any(|s| s == xdg_toplevel::State::Suspended as u32);
            assert!(c.version >= 6 || !suspended, "a version 5 window received suspended");
            if c.suspended.len() <= *n {
                c.suspended.resize(*n + 1, false);
            }
            c.suspended[*n] = suspended;
        }
    }
}

// (Each configure answered as it comes: the windows keep the size they
// drew.)
impl Dispatch<xdg_surface::XdgSurface, usize> for Client {
    fn event(c: &mut Self, xdg: &xdg_surface::XdgSurface, event: xdg_surface::Event, n: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            c.configured.push(*n);
        }
    }
}

struct NextFrame;
impl Dispatch<wl_callback::WlCallback, NextFrame> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &NextFrame, _: &Connection, _: &QueueHandle<Self>) {
        c.drew = true;
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, event: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            c.synced += 1;
        }
    }
}

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore XdgToplevelIconManagerV1);
delegate_noop!(Client: ignore XdgToplevelIconV1);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);

struct Window {
    surface: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
}

struct App {
    deadline: Instant,
    conn: Connection,
    queue: EventQueue<Client>,
    client: Client,
    pool: wl_shm_pool::WlShmPool,
    file: File,
    scale: i32,
    windows: Vec<Window>,
}

/// Each window's size, in points.
const SIZE: (i32, i32) = (320, 240);

fn centre(file: &File, (w, h): (i32, i32)) -> [u8; 3] {
    let mut bgr = [0; 3];
    file.read_exact_at(&mut bgr, ((h / 2 * w + w / 2) * 4) as u64).unwrap();
    bgr
}

const POOL: usize = (SIZE.0 * SIZE.1 * 4 * 4) as usize;

impl App {
    fn connect(server: &Server, version: u32) -> Self {
        let conn = Connection::from_socket(UnixStream::connect(&server.wayland).expect("connect")).expect("wayland connection");
        let mut queue = conn.new_event_queue::<Client>();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut client = Client { version, ..Client::default() };
        let _registered = conn.display().sync(&qh, ());
        pump_until(server.deadline, &mut queue, &mut client, "the Wayland registry round trip", |c| c.synced == 1);
        assert!(client.compositor.is_some() && client.shm.is_some() && client.wm.is_some(), "the server's required Wayland globals");
        let file = tempfile::tempfile_in(server.dir.path()).expect("a file for the windows' buffers");
        file.write_all_at(&vec![255; POOL], POOL as u64).unwrap();
        let pool = client.shm.as_ref().unwrap().create_pool(file.as_fd(), (POOL * 2) as i32, &qh, ());
        App { deadline: server.deadline, conn, queue, client, pool, file, scale: server.scale(), windows: Vec::new() }
    }

    fn toplevel(&mut self, app_id: &str) -> Window {
        let qh = self.queue.handle();
        let n = self.windows.len();
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = self.client.wm.as_ref().unwrap().get_xdg_surface(&surface, &qh, n);
        let toplevel = xdg.get_toplevel(&qh, n);
        toplevel.set_app_id(app_id.into());
        surface.set_buffer_scale(self.scale);
        Window { surface, _xdg: xdg, toplevel }
    }

    fn open(&mut self, app_id: &str) -> usize {
        let n = self.windows.len();
        let window = self.toplevel(app_id);
        let qh = self.queue.handle();
        let surface = &window.surface;
        surface.commit();
        self.pump_until("the first configure", |c| c.configured.contains(&n));
        let (w, h) = (SIZE.0 * self.scale, SIZE.1 * self.scale);
        let buffer = self.pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        buffer.destroy();
        self.windows.push(window);
        self.sync();
        n
    }

    fn share(&mut self, source: Source) -> session::ExtImageCopyCaptureSessionV1 {
        let session = self.client.copier.as_ref().unwrap().create_session(&source, copy::Options::empty(), &self.queue.handle(), ());
        source.destroy();
        self.pump_until("the share's buffer size", |c| c.size.is_some());
        session
    }

    fn share_window(&mut self, server: &Server, app_id: &str) -> session::ExtImageCopyCaptureSessionV1 {
        let name = format!("olo-{}", server.id(app_id));
        self.pump_until("the window's share handle", |c| c.handles.contains_key(&name));
        let source = self.client.windows.as_ref().unwrap().create_source(&self.client.handles[&name], &self.queue.handle(), ());
        self.client.size = None;
        self.share(source)
    }

    /// Ask for `frame` in `buffer`, all of it stale.
    fn capture(&mut self, frame: &frame::ExtImageCopyCaptureFrameV1, buffer: &wl_buffer::WlBuffer) {
        frame.attach_buffer(buffer);
        frame.damage_buffer(0, 0, i32::MAX, i32::MAX);
        (self.client.ready, self.client.failed) = (false, None);
        self.client.damage.clear();
        frame.capture();
    }

    /// The damage told of the frame asked for last, or why it failed.
    fn captured(&mut self) -> Result<Vec<Rect>, WEnum<frame::FailureReason>> {
        self.pump_until("the shared frame", |c| c.ready || c.failed.is_some());
        self.client.failed.map_or(Ok(std::mem::take(&mut self.client.damage)), Err)
    }

    fn pointer(&self) -> wl_pointer::WlPointer {
        self.client.seat.as_ref().unwrap().get_pointer(&self.queue.handle(), ())
    }

    /// A session of the pointer's picture on the display.
    fn cursor_session(&self, pointer: &wl_pointer::WlPointer) -> cursor::ExtImageCopyCaptureCursorSessionV1 {
        let (c, qh) = (&self.client, self.queue.handle());
        let source = c.displays.as_ref().unwrap().create_source(c.output.as_ref().unwrap(), &qh, ());
        let session = c.copier.as_ref().unwrap().create_pointer_cursor_session(&source, pointer, &qh, ());
        source.destroy();
        session
    }

    fn capture_into(&mut self, share: &session::ExtImageCopyCaptureSessionV1, buffer: &wl_buffer::WlBuffer, damage: Option<(i32, i32, i32, i32)>) {
        let frame = share.create_frame(&self.queue.handle(), ());
        frame.attach_buffer(buffer);
        if let Some((x, y, w, h)) = damage {
            frame.damage_buffer(x, y, w, h);
        }
        (self.client.ready, self.client.failed) = (false, None);
        frame.capture();
        self.captured().unwrap();
        frame.destroy();
    }

    /// A buffer for a frame of a share, and its pixels' file.
    fn buffer(&self, server: &Server, w: i32, h: i32) -> (wl_buffer::WlBuffer, File) {
        let qh = self.queue.handle();
        let file = tempfile::tempfile_in(server.dir.path()).unwrap();
        file.set_len((w * h * 4) as u64).unwrap();
        let pool = self.client.shm.as_ref().unwrap().create_pool(file.as_fd(), w * h * 4, &qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        pool.destroy();
        (buffer, file)
    }

    /// Turn window `n` white, or black again.
    fn paint(&self, n: usize, white: bool) {
        let (w, h) = (SIZE.0 * self.scale, SIZE.1 * self.scale);
        let next = self.pool.create_buffer(if white { POOL as i32 } else { 0 }, w, h, w * 4, wl_shm::Format::Xrgb8888, &self.queue.handle(), ());
        let surface = &self.windows[n].surface;
        surface.attach(Some(&next), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
        next.destroy();
    }

    fn centre_pixel(&mut self, server: &Server, share: &session::ExtImageCopyCaptureSessionV1) -> [u8; 3] {
        let (w, h) = self.client.size.unwrap();
        let (buffer, file) = self.buffer(server, w, h);
        self.capture_into(share, &buffer, Some((0, 0, w, h)));
        buffer.destroy();
        centre(&file, (w, h))
    }

    fn pump_until(&mut self, what: &str, done: impl Fn(&Client) -> bool) {
        pump_until(self.deadline, &mut self.queue, &mut self.client, what, done);
    }

    /// A round trip: every event app_server has sent is in.
    fn sync(&mut self) {
        let before = self.client.synced;
        let _cb = self.conn.display().sync(&self.queue.handle(), ());
        self.pump_until("a round trip", |c| c.synced > before);
    }

    /// Whether window `n` was last told it is out of sight.
    fn away(&self, n: usize) -> bool {
        self.client.suspended.get(n).copied().unwrap_or(false)
    }

    /// Waits for window `n` to be told it is out of sight (`away`) or
    /// back.
    fn told(&mut self, n: usize, away: bool, what: &str) {
        self.pump_until(what, |c| c.suspended.get(n).copied().unwrap_or(false) == away);
    }
}

#[test]
fn a_window_out_of_sight_is_told_so_and_told_again_when_it_is_back() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let a = app.open("olo.test.out-of-sight.a");
    let b = app.open("olo.test.out-of-sight.b");
    let id_a = server.id("olo.test.out-of-sight.a");
    assert!(!app.away(a) && !app.away(b), "both are in sight as they open");

    // Minimized, and brought back.
    server.ask(Request::Minimize { id: id_a });
    app.told(a, true, "A to be told it is out of sight once minimized");
    app.sync();
    assert!(!app.away(b), "B, still in sight, was told it is away");
    server.ask(Request::Activate { id: id_a });
    app.told(a, false, "A to be told it is back once brought back");

    // Moved to a workspace the display doesn't show, and shown there.
    server.ask(Request::MoveToWorkspace { id: id_a, index: 1, output: None });
    app.told(a, true, "A to be told it is out of sight on workspace 2");
    server.ask(Request::SwitchWorkspace { index: 1, output: None });
    app.told(a, false, "A to be told it is back once workspace 2 shows");
    app.told(b, true, "B to be told it is out of sight once workspace 1 no longer shows");

    // The display back on the first workspace.
    server.ask(Request::SwitchWorkspace { index: 0, output: None });
    app.told(b, false, "B to be told it is back once workspace 1 shows again");
    app.told(a, true, "A to be told it is out of sight again");

    // The overview shows every workspace's windows, drawing: A is in
    // sight while it is open, and out of it once it has gone.
    let Reply::Overview { overview } = server.request(&Request::Overview { show: Some(true), app: None }) else { panic!("no overview") };
    assert!(overview.shown, "the overview opened");
    app.told(a, false, "A to be told it is in sight in the overview");
    let Reply::Overview { .. } = server.request(&Request::Overview { show: Some(false), app: None }) else { panic!("no overview") };
    app.told(a, true, "A to be told it is out of sight once the overview has gone");
    app.sync();
    assert!(!app.away(b), "B, in sight throughout, was told it is away");
}

#[test]
fn a_running_share_follows_moves_between_hidden_workspaces() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let mut old = App::connect(&server, 5);
    let a = app.open("olo.test.amber");
    let id = server.id("olo.test.amber");
    let b = app.open("olo.test.blue");
    let other = server.id("olo.test.blue");
    old.open("olo.test.old");
    server.move_to(server.id("olo.test.old"), 1);
    server.move_to(other, 1);
    server.move_to(id, 2);
    app.sync();
    old.sync();
    assert!(app.away(a) && app.away(b));
    let before = old.client.configured.len();

    // Neither move parks or brings back a window. Keep workspace 1 on
    // screen and workspace 2 in the same share throughout.
    let source = app.client.workspaces.as_ref().unwrap().create_workspace_source(app.client.output.as_ref().unwrap(), 1, &app.queue.handle(), ());
    let share = app.share(source);
    app.told(b, false, "the workspace share to start");
    assert!(app.away(a));
    server.move_to(id, 1);
    app.sync();
    let entered = !app.away(a);
    server.move_to(other, 2);
    app.sync();
    assert_eq!((entered, app.away(b)), (true, true), "Amber should start drawing and Blue should stop");
    share.destroy();
    app.told(a, true, "the share to end");
    old.sync();
    assert_eq!(old.client.configured.len(), before, "a share sent a version 5 window an extra configure");
}

/// A share of the workspace showing keeps to that workspace while the
/// display slides under a swipe's fingers to the next one: the next
/// workspace's (black) window, held all the way in, is on the screen but
/// never in the share. A share drawn from the screen's picture as it
/// slid would fail here.
#[test]
fn a_workspace_share_keeps_to_its_workspace_while_the_display_slides() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    app.open("olo.test.next");
    let id = server.id("olo.test.next");
    let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no windows") };
    let frame = windows.into_iter().find(|w| w.id == id).and_then(|w| w.frame).expect("the window's frame");
    server.ask(Request::Place { id, frame: Frame { x: (1280 / server.scale() - frame.width) / 2, y: (800 / server.scale() - frame.height) / 2, ..frame } });
    server.move_to(id, 1);
    app.sync();

    let source = app.client.workspaces.as_ref().unwrap().create_workspace_source(app.client.output.as_ref().unwrap(), 0, &app.queue.handle(), ());
    let share = app.share(source);
    assert_ne!(app.centre_pixel(&server, &share), [0; 3], "the next workspace's window shows in the share at rest");
    // Four fingers a whole workspace across, held: the next one fills the screen.
    server.ask(Request::Synthetic { events: vec![SyntheticEvent::SwipeBegin { fingers: 4 }, SyntheticEvent::SwipeMove { dx: -400.0, dy: 0.0, ms: None }] });
    let path = server.dir.path().join("shot.rgba");
    server.ask(Request::Screenshot { path: path.to_string_lossy().into_owned(), output: None, window: None, border: true, pointer: false, format: ImageFormat::Rgba, as_shown: false });
    let shot = std::fs::read(&path).unwrap();
    let (w, h) = (u32::from_le_bytes(shot[0..4].try_into().unwrap()), u32::from_le_bytes(shot[4..8].try_into().unwrap()));
    let at = 8 + ((h / 2 * w + w / 2) * 4) as usize;
    assert_eq!(shot[at..at + 3], [0; 3], "the screen doesn't show the next workspace's window slid in");
    assert_ne!(app.centre_pixel(&server, &share), [0; 3], "the share showed the next workspace sliding in");
}

#[test]
fn sharing_a_minimized_window_keeps_its_picture_live() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let a = app.open("olo.test.amber");
    let id = server.id("olo.test.amber");
    server.ask(Request::Minimize { id });
    app.told(a, true, "the window to minimize");
    let name = format!("olo-{id}");
    app.pump_until("the window's share handle", |c| c.handles.contains_key(&name));
    let qh = app.queue.handle();
    let source = app.client.windows.as_ref().unwrap().create_source(&app.client.handles[&name], &qh, ());
    let share = app.share(source);
    app.told(a, false, "the window share to start");
    assert_eq!(app.centre_pixel(&server, &share), [0; 3]);

    // The second half of the pool holds a white frame.
    let (w, h) = (SIZE.0 * app.scale, SIZE.1 * app.scale);
    let buffer = app.pool.create_buffer(POOL as i32, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
    let surface = &app.windows[a].surface;
    let _frame = surface.frame(&qh, NextFrame);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, w, h);
    surface.commit();
    buffer.destroy();
    app.sync();
    assert_eq!(app.centre_pixel(&server, &share), [255; 3]);
    app.pump_until("a frame callback for the shared window", |c| c.drew);
    share.destroy();
    app.told(a, true, "the direct share to end");
}

/// The viewer keeps a padded buffer. A small update near the top
/// and a repair requested elsewhere must both land in the right row.
#[test]
fn a_shared_window_repairs_the_viewers_buffer_alongside_its_own_changes() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let a = app.open("olo.test.share");
    let name = format!("olo-{}", server.id("olo.test.share"));
    app.pump_until("the window's share handle", |c| c.handles.contains_key(&name));
    let qh = app.queue.handle();
    let source = app.client.windows.as_ref().unwrap().create_source(&app.client.handles[&name], &qh, ());
    let share = app.share(source);
    let (w, h) = app.client.size.unwrap();
    assert_eq!((w, h), (SIZE.0 * app.scale, SIZE.1 * app.scale));
    let stride = w * 4 + 16;
    let len = 32 + h * stride;
    let file = tempfile::tempfile_in(server.dir.path()).unwrap();
    file.write_all_at(&vec![0xaa; len as usize], 0).unwrap();
    let pool = app.client.shm.as_ref().unwrap().create_pool(file.as_fd(), len, &qh, ());
    let buffer = pool.create_buffer(32, w, h, stride, wl_shm::Format::Xrgb8888, &qh, ());
    app.capture_into(&share, &buffer, Some((0, 0, w, h)));
    let at = |x, y| (32 + y * stride + x * 4) as u64;
    let pixel = |x, y| {
        let mut bgr = [0; 3];
        file.read_exact_at(&mut bgr, at(x, y)).unwrap();
        bgr
    };
    assert_eq!(pixel(24, 18), [0; 3]);
    file.write_all_at(&[255; 4], at(63, 45)).unwrap();
    // (Written over without a word to app_server, to see what it copies.)
    file.write_all_at(&[0x55; 4], at(w - 1, h - 1)).unwrap();

    // Two otherwise black frames differ in a small square.
    let mut next = vec![0; POOL];
    for y in 16..32 {
        let start = ((y * w + 20) * 4) as usize;
        next[start..start + 16 * 4].fill(255);
    }
    app.file.write_all_at(&next, POOL as u64).unwrap();
    let paint = |app: &App, offset| {
        let surface = &app.windows[a].surface;
        let next = app.pool.create_buffer(offset, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&next), 0, 0);
        surface.damage_buffer(20, 16, 16, 16);
        surface.commit();
        next.destroy();
    };
    paint(&app, POOL as i32);
    app.capture_into(&share, &buffer, Some((63, 45, 1, 1)));
    assert_eq!(pixel(24, 18), [255; 3]);
    assert_eq!(pixel(63, 45), [0; 3]);
    assert_eq!(pixel(24, h - 19), [0; 3]);
    assert_eq!(pixel(w, 18), [0xaa; 3], "row padding");
    assert_eq!(pixel(w - 1, h - 1), [0x55; 3], "only the bounds of the damage are copied");
    paint(&app, 0);
    app.capture_into(&share, &buffer, None);
    assert_eq!(pixel(24, 18), [0; 3]);

    // Give the session a different, empty buffer for the next update,
    // without saying that it is new.
    paint(&app, POOL as i32);
    let fresh = pool.create_buffer(32, w, h, stride, wl_shm::Format::Argb8888, &qh, ());
    file.write_all_at(&vec![0xaa; len as usize], 0).unwrap();
    app.capture_into(&share, &fresh, None);
    assert_eq!(pixel(24, 18), [255; 3]);
    assert_eq!(pixel(w - 1, h - 1), [0; 3]);
    fresh.destroy();
    buffer.destroy();
    pool.destroy();
    share.destroy();
}

/// A viewer can use one buffer for two shares, and take back a request
/// for a frame. Neither share's buffer may end up with the other's
/// picture, and a frame taken back doesn't use up the change that the
/// next request waits for.
#[test]
fn two_shares_of_one_buffer_keep_their_pictures_apart() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let mut shares = Vec::new();
    for app_id in ["olo.test.share.a", "olo.test.share.b"] {
        app.open(app_id);
        shares.push(app.share_window(&server, app_id));
    }
    let (a, b) = (0, 1);
    let qh = app.queue.handle();
    let (w, h) = app.client.size.unwrap();
    let len = w * h * 4;
    let file = tempfile::tempfile_in(server.dir.path()).unwrap();
    file.set_len(2 * len as u64).unwrap();
    let pool = app.client.shm.as_ref().unwrap().create_pool(file.as_fd(), 2 * len, &qh, ());
    let [one, two] = [0, len].map(|at| pool.create_buffer(at, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ()));
    // The last pixel of `one`, far from B's changes.
    let corner = || {
        let mut bgr = [0; 3];
        file.read_exact_at(&mut bgr, (len - 4) as u64).unwrap();
        bgr
    };
    // The windows start black. The pool's second half is white.
    let paint = |app: &App, n: usize, offset: usize, (dw, dh)| {
        let surface = &app.windows[n].surface;
        let next = app.pool.create_buffer(offset as i32, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&next), 0, 0);
        surface.damage_buffer(0, 0, dw, dh);
        surface.commit();
        next.destroy();
    };
    let all = Some((0, 0, w, h));

    app.capture_into(&shares[a], &two, all);
    let taken_back = shares[a].create_frame(&qh, ());
    taken_back.attach_buffer(&one);
    taken_back.damage_buffer(0, 0, w, h);
    taken_back.capture();
    taken_back.destroy();
    app.capture_into(&shares[b], &one, all);
    // Both change before the display's next frame, A in every pixel.
    paint(&app, a, POOL, (w, h));
    paint(&app, b, 0, (8, 8));
    app.capture_into(&shares[b], &one, None);
    assert_eq!(corner(), [0; 3], "the frame taken back was drawn");

    // The buffer goes to A and back to B, with no word of it to B's share.
    app.capture_into(&shares[a], &one, all);
    assert_eq!(corner(), [255; 3]);
    paint(&app, b, 0, (8, 8));
    app.capture_into(&shares[b], &one, None);
    assert_eq!(corner(), [0; 3], "B's share left A's picture in the buffer");
}

/// A frame that fails must not use up the change it was for: the viewer
/// asks again, and nothing else may ever change.
#[test]
fn a_frame_that_fails_leaves_its_change_to_the_next() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let n = app.open("olo.test.amber");
    let share = app.share_window(&server, "olo.test.amber");
    let (w, h) = app.client.size.unwrap();
    let (wide, _) = app.buffer(&server, w + 1, h);
    let (good, file) = app.buffer(&server, w, h);
    let capture = |app: &mut App, buffer| {
        let frame = share.create_frame(&app.queue.handle(), ());
        app.capture(&frame, buffer);
        let told = app.captured();
        frame.destroy();
        told
    };
    let refused = Err(WEnum::Value(frame::FailureReason::BufferConstraints));
    let whole = Ok(vec![(0, 0, w, h)]);
    assert_eq!(capture(&mut app, &wide), refused);
    assert_eq!(capture(&mut app, &good), whole, "the first frame");
    app.paint(n, true);
    assert_eq!(capture(&mut app, &wide), refused);
    assert_eq!(capture(&mut app, &good), whole, "the frame after a failed one");
    assert_eq!(centre(&file, (w, h)), [255; 3]);
}

/// "This request doesn't affect ext_image_copy_capture_frame_v1 objects
/// created by this object": a viewer may end its share as soon as it has
/// asked for its last frame. The share's hidden window draws until that
/// frame has come or gone, and no longer.
#[test]
fn a_frame_outlives_its_share() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let n = app.open("olo.test.amber");
    server.move_to(server.id("olo.test.amber"), 1);
    app.told(n, true, "the window's workspace to hide");

    let mut asked = None;
    for ended in ["before it is captured", "while it waits", "while it waits, then taken back"] {
        let share = app.share_window(&server, "olo.test.amber");
        app.told(n, false, "the share to start");
        let size = app.client.size.unwrap();
        let (buffer, file) = app.buffer(&server, size.0, size.1);
        let frame = if ended == "before it is captured" {
            let frame = share.create_frame(&app.queue.handle(), ());
            share.destroy();
            app.sync();
            app.capture(&frame, &buffer);
            frame
        } else {
            app.capture_into(&share, &buffer, Some((0, 0, size.0, size.1)));
            let frame = share.create_frame(&app.queue.handle(), ());
            app.capture(&frame, &buffer);
            app.sync();
            share.destroy();
            app.sync();
            assert!(!app.away(n), "the window stopped drawing for the frame that waits");
            frame
        };
        if ended.ends_with("taken back") {
            frame.destroy();
        } else {
            app.paint(n, true);
            assert_eq!(app.captured().map(|_| ()), Ok(()), "its share ended {ended}");
            if ended == "while it waits" {
                assert_eq!(centre(&file, size), [255; 3]);
            }
            // (Kept: the share has to end without its destroy.)
            asked = Some(frame);
        }
        app.told(n, true, "the last frame to end the share");
        app.paint(n, false);
    }
    drop(asked);
}

/// The same of the cursor's picture, where a frame that failed has left
/// the first one to come. The capture session of a cursor session that
/// went is still the viewer's to use, and hears the cursor's new size.
#[test]
fn a_cursor_frame_outlives_its_session() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let qh = app.queue.handle();
    let cursor = app.cursor_session(&app.pointer());
    let share = cursor.get_capture_session(&qh, ());
    app.pump_until("the cursor's buffer size", |c| c.size.is_some());
    let (w, h) = app.client.size.unwrap();
    let pool = app.client.shm.as_ref().unwrap().create_pool(app.file.as_fd(), (POOL * 2) as i32, &qh, ());
    let [wide, good] = [w + 1, w].map(|w| pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ()));

    let frame = share.create_frame(&qh, ());
    app.capture(&frame, &wide);
    assert_eq!(app.captured(), Err(WEnum::Value(frame::FailureReason::BufferConstraints)));
    frame.destroy();
    let frame = share.create_frame(&qh, ());
    cursor.destroy();
    app.sync();
    app.capture(&frame, &good);
    assert_eq!(app.captured(), Ok(vec![(0, 0, w, h)]));
    frame.destroy();
    app.sync();
    // (A protocol error would end the connection.)
    for _ in 0..2 {
        share.create_frame(&qh, ()).destroy();
        app.sync();
    }

    server.ask(Request::ConfigureOutput { name: "HEADLESS-1".into(), config: OutputConfig { scale: Some(1.0), ..Default::default() } });
    let frame = share.create_frame(&qh, ());
    app.capture(&frame, &good);
    assert_eq!(app.captured(), Err(WEnum::Value(frame::FailureReason::BufferConstraints)));
    frame.destroy();
    app.sync();
    let (w, h) = app.client.size.filter(|size| *size != (w, h)).expect("the cursor's new size");
    let small = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ());
    let frame = share.create_frame(&qh, ());
    app.capture(&frame, &small);
    assert_eq!(app.captured(), Ok(vec![(0, 0, w, h)]));
}

/// A window can close while its viewer asks for frames. Each one hears
/// that the share stopped, also one made before and captured after, whose
/// share the viewer may have ended by then. The viewer stays connected.
#[test]
fn a_viewer_survives_the_window_it_shows() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let mut viewer = App::connect(&server, 6);
    let n = app.open("olo.test.amber");
    let [waits, idle, over] = [(); 3].map(|_| viewer.share_window(&server, "olo.test.amber"));
    let (w, h) = viewer.client.size.unwrap();
    let (buffer, _) = viewer.buffer(&server, w, h);
    let qh = viewer.queue.handle();
    let late = [&idle, &over].map(|share| share.create_frame(&qh, ()));
    over.destroy();
    viewer.capture_into(&waits, &buffer, Some((0, 0, w, h)));
    let waiting = waits.create_frame(&qh, ());
    viewer.capture(&waiting, &buffer);
    viewer.sync();
    app.windows[n].toplevel.destroy();
    app.windows[n]._xdg.destroy();
    app.windows[n].surface.destroy();
    app.sync();
    let stopped = Err(WEnum::Value(frame::FailureReason::Stopped));
    assert_eq!(viewer.captured(), stopped, "the frame that waited");
    waiting.destroy();
    viewer.sync();
    assert!(viewer.client.stopped);
    let mut refused = |frame: frame::ExtImageCopyCaptureFrameV1| {
        viewer.capture(&frame, &buffer);
        assert_eq!(viewer.captured(), stopped);
        frame.destroy();
        viewer.sync();
    };
    for frame in late {
        refused(frame);
    }
    // (A session forgotten too early keeps the second frame for good, and
    // refuses the third as a duplicate.)
    for _ in 0..3 {
        refused(idle.create_frame(&qh, ()));
    }
}

/// A cursor session gives its capture session once. A client that asks
/// again is cut off, and nobody else is.
#[test]
fn asking_twice_for_a_cursors_share_ends_only_that_client() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let mut other = App::connect(&server, 6);
    let cursor = app.cursor_session(&app.pointer());
    let _twice = [(); 2].map(|_| cursor.get_capture_session(&app.queue.handle(), ()));
    assert!(app.queue.roundtrip(&mut app.client).is_err());
    let error = app.conn.protocol_error().expect("a protocol error");
    assert_eq!((error.object_interface.as_str(), error.code), ("ext_image_copy_capture_cursor_session_v1", cursor::Error::DuplicateSession as u32));
    other.sync();
}

/// Nothing is drawn on a hidden, bare workspace, so only its colour can
/// change in a share of it.
#[test]
fn a_share_of_a_hidden_bare_workspace_follows_its_colour() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let source = app.client.workspaces.as_ref().unwrap().create_workspace_source(app.client.output.as_ref().unwrap(), 1, &app.queue.handle(), ());
    let share = app.share(source);
    let (w, h) = app.client.size.unwrap();
    let (buffer, file) = app.buffer(&server, w, h);
    app.capture_into(&share, &buffer, Some((0, 0, w, h)));
    let frame = share.create_frame(&app.queue.handle(), ());
    app.capture(&frame, &buffer);
    app.sync();
    let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
    settings.workspace_colors = vec![[10, 200, 30]; 2];
    server.ask(Request::SetSettings { settings });
    assert_eq!(app.captured(), Ok(vec![(0, 0, w, h)]));
    assert_eq!(centre(&file, (w, h)), [30, 200, 10]);
}

/// A program may open a share for every picture it takes, for days. So
/// may one that follows the pointer.
#[test]
fn shares_that_ended_are_forgotten() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let qh = app.queue.handle();
    let kept = || {
        let status = std::fs::read_to_string(format!("/proc/{}/status", server.pid)).unwrap();
        let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap();
        line.trim().trim_end_matches(" kB").parse::<u64>().unwrap()
    };
    let pointer = app.pointer();
    let open_and_close = |app: &mut App, shares: usize| {
        for n in 0..shares {
            let source = app.client.workspaces.as_ref().unwrap().create_workspace_source(app.client.output.as_ref().unwrap(), 1, &qh, ());
            let share = app.client.copier.as_ref().unwrap().create_session(&source, copy::Options::empty(), &qh, ());
            source.destroy();
            share.destroy();
            let cursor = app.cursor_session(&pointer);
            let share = cursor.get_capture_session(&qh, ());
            cursor.destroy();
            share.destroy();
            if n % 500 == 499 {
                app.sync();
            }
        }
    };
    open_and_close(&mut app, 2_000);
    let before = kept();
    open_and_close(&mut app, 20_000);
    let grew = kept().saturating_sub(before);
    println!("20,000 shares and cursor sessions left {grew} KiB");
    assert!(grew < 8 << 10, "20,000 shares and cursor sessions that ended left {grew} KiB in app_server");
}

#[test]
fn parked_before_its_first_commit_gets_suspended_in_its_first_configure() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let window = app.toplevel("olo.test.amber");
    app.sync();
    server.move_to(server.id("olo.test.amber"), 1);
    app.sync();
    assert!(app.client.configured.is_empty());
    window.surface.commit();
    app.pump_until("the first configure", |c| !c.configured.is_empty());
    assert!(app.away(0));
}

/// A window icon may lose its buffer before the client destroys the icon.
/// The same connection must still be able to change the window title.
#[test]
fn losing_an_icon_buffer_keeps_the_window_connected() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let n = app.open("olo.test.amber");
    let qh = app.queue.handle();
    let icon = app.client.icons.as_ref().unwrap().create_icon(&qh, ());
    let file = tempfile::tempfile_in(server.dir.path()).unwrap();
    file.set_len(32 * 32 * 4).unwrap();
    let pool = app.client.shm.as_ref().unwrap().create_pool(file.as_fd(), 32 * 32 * 4, &qh, ());
    let buffer = pool.create_buffer(0, 32, 32, 32 * 4, wl_shm::Format::Argb8888, &qh, ());
    icon.add_buffer(&buffer, 1);
    app.client.icons.as_ref().unwrap().set_icon(&app.windows[n].toplevel, Some(&icon));
    app.windows[n].surface.commit();
    app.sync();

    pool.destroy();
    buffer.destroy();
    app.sync();
    app.windows[n].toplevel.set_title("Amber".into());
    app.windows[n].surface.commit();
    icon.destroy();
    app.sync();
    let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no windows") };
    assert!(windows.iter().any(|w| w.app_id == "olo.test.amber" && w.title == "Amber"));
}
