//! Where a new window opens (`TilingSettings::new_window_place`,
//! Preferences ▸ Windows ▸ New Windows in Standard Mode), on a headless app_server
//! with real Wayland clients:
//!
//! - By default, in BeOS's cascade from the display's top left: a second
//!   window a cascade step from the first.
//! - With the middle chosen, a window opens in the middle of the display.
//!   Where a window is already, the next opens a step down and to the
//!   right of it, whether it has the same size (the same top left) or
//!   another (the same middle).
//! - A dialog still opens over its window, a quarter of the way down.
//! - A window that sizes itself after it shows keeps its middle, or a
//!   dialog its place over its window, until a press lands on it or a key
//!   goes to it. From then on it keeps its top and its middle across, held
//!   inside the display.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{fs::DirBuilderExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use olo_protocol::{Frame, NewWindowPlace, Reply, Request, SyntheticEvent};
use tempfile::TempDir;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::ObjectId,
    delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1;
use wayland_protocols::xdg::shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base};

const SERVER_HANG_GUARD: Duration = Duration::from_secs(75);
const CONFIGURE_HANG_GUARD: Duration = Duration::from_secs(75);
/// The cascade's step (app_server's `tiling::CASCADE`).
const STEP: i32 = 24;
/// How far app_server keeps a window that changed its size from the
/// display's right and bottom edges (`shell::ON_SCREEN_MARGIN`).
const MARGIN: i32 = 8;
/// evdev's left button and A key.
const BTN_LEFT: u32 = 0x110;
const KEY_A: u32 = 30;

struct Server {
    child: Child,
    dir: TempDir,
    wayland: PathBuf,
    ipc: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(screens: &str) -> Self {
        let dir = test_dir::new("nwp.");
        let (runtime, home) = (dir.path().join("r"), dir.path().join("h"));
        std::fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        std::fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
        let log = dir.path().join("app_server.log");
        let log_file = File::create(&log).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_olo-app-server"));
        cmd.args(["--headless", screens])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("OLO_REALTIME", "0")
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/bus", runtime.display()))
            .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/system", runtime.display()))
            .env("RUST_LOG", "info")
            // Test compositors draw in software, never on the person's GPU.
            .env("OLO_HEADLESS_RENDERER", "software")
            .env("LIBGL_ALWAYS_SOFTWARE", "1")
            .env("GALLIUM_DRIVER", "llvmpipe")
            .env("LP_NUM_THREADS", "2")
            .stdout(Stdio::from(log_file.try_clone().unwrap()))
            .stderr(Stdio::from(log_file));
        if let Some(mesa) = ["/usr/share/glvnd/egl_vendor.d/50_mesa.json", "/etc/glvnd/egl_vendor.d/50_mesa.json"].into_iter().find(|p| Path::new(p).is_file()) {
            cmd.env("__EGL_VENDOR_LIBRARY_FILENAMES", mesa);
        }
        let child = cmd.spawn().expect("spawn headless olo-app-server");
        let mut server = Server { child, dir, wayland: runtime.join("wayland-1"), ipc: runtime.join("olo-wayland-1.sock") };
        let deadline = Instant::now() + SERVER_HANG_GUARD;
        while UnixStream::connect(&server.ipc).is_err() {
            if server.child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                panic!("server exited or hit the IPC hang guard: {}", std::fs::read_to_string(&log).unwrap_or_default());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(server.request(&Request::Ping), Reply::Pong { .. }));
        server
    }

    fn request(&self, req: &Request) -> Reply {
        let mut stream = UnixStream::connect(&self.ipc).expect("connect to IPC");
        stream.set_read_timeout(Some(CONFIGURE_HANG_GUARD)).unwrap();
        stream.set_write_timeout(Some(CONFIGURE_HANG_GUARD)).unwrap();
        writeln!(stream, "{}", serde_json::to_string(req).unwrap()).map_err(|error| ipc_error("sending an IPC request", error)).unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).map_err(|error| ipc_error("waiting for an IPC reply", error)).unwrap();
        serde_json::from_str(line.trim()).unwrap_or_else(|e| panic!("bad reply {line:?}: {e}"))
    }

    fn choose(&self, place: NewWindowPlace) {
        let Reply::Settings { mut settings, .. } = self.request(&Request::GetSettings) else { panic!("no settings") };
        settings.tiling.new_window_place = Some(place);
        assert!(matches!(self.request(&Request::SetSettings { settings }), Reply::Ok));
    }

    /// The room for windows on the display. With no Deskbar here it is
    /// the whole screen, so its middle is the screen's.
    fn room(&self) -> Frame {
        let Reply::UsableAreas { areas } = self.request(&Request::UsableAreas) else { panic!("no usable areas") };
        areas.into_iter().next().expect("a display").area
    }

    fn scale(&self) -> i32 {
        let Reply::Outputs { outputs } = self.request(&Request::Outputs) else { panic!("no outputs") };
        let scale = outputs.first().expect("a display").scale;
        assert_eq!(scale.fract(), 0.0, "the test draws at a whole scale");
        scale as i32
    }

    fn id(&self, app_id: &str) -> u64 {
        let Reply::Windows { windows } = self.request(&Request::ListWindows) else { panic!("no windows") };
        windows.into_iter().find(|w| w.app_id == app_id).unwrap_or_else(|| panic!("no window {app_id}")).id
    }

    /// Input as the person's, through app_server's own input path.
    fn input(&self, events: Vec<SyntheticEvent>) {
        let reply = self.request(&Request::Synthetic { events });
        assert!(matches!(reply, Reply::Ok), "input refused: {reply:?}");
    }

    /// A click at `x`, `y` in window `app_id`'s content.
    fn click(&self, app_id: &str, (x, y): (f64, f64)) {
        let window = self.id(app_id);
        self.input(vec![
            SyntheticEvent::MoveOn { window, x, y },
            SyntheticEvent::Button { button: BTN_LEFT, pressed: true },
            SyntheticEvent::Button { button: BTN_LEFT, pressed: false },
        ]);
    }

    /// Window `app_id` moved to `x`, `y`, as by hand or by an agent.
    fn place(&self, app_id: &str, (x, y): (i32, i32)) {
        let frame = Frame { x, y, ..self.frame(app_id) };
        assert!(matches!(self.request(&Request::Place { id: self.id(app_id), frame }), Reply::Ok));
    }

    /// Window `app_id`'s frame (tab and border included), once it has
    /// stopped settling.
    fn frame(&self, app_id: &str) -> Frame {
        let deadline = Instant::now() + CONFIGURE_HANG_GUARD;
        loop {
            let Reply::Windows { windows } = self.request(&Request::ListWindows) else { panic!("no windows") };
            let w = windows.into_iter().find(|w| w.app_id == app_id).unwrap_or_else(|| panic!("no window {app_id}"));
            if !w.settling
                && let Some(frame) = w.frame
            {
                return frame;
            }
            assert!(Instant::now() < deadline, "hit the hang guard waiting for {app_id} to settle");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn ipc_error(what: &str, error: std::io::Error) -> String {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    if matches!(error.kind(), TimedOut | WouldBlock) { format!("hit the IPC hang guard while {what}: {error}") } else { format!("failed while {what}: {error}") }
}

/// One Wayland connection: an app with one window or more.
#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    activation: Option<xdg_activation_v1::XdgActivationV1>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    /// Configures received, by the window's number, not yet answered.
    configures: Vec<(usize, u32)>,
    sizes: Vec<(ObjectId, i32, i32)>,
    synced: usize,
    /// The surfaces the pointer and the keyboard are on.
    pointer_on: Option<ObjectId>,
    keyboard_on: Option<ObjectId>,
    /// Each button press as it came: its serial and the surface it was on.
    pressed: Vec<(u32, Option<ObjectId>)>,
    /// The surface each key press went to.
    keyed: Vec<Option<ObjectId>>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_activation_v1" => c.activation = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => c.wm = Some(registry.bind(name, version.min(2), qh, ())),
                "wl_seat" => c.seat = Some(registry.bind(name, version.min(5), qh, ())),
                _ => {}
            }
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

impl Dispatch<xdg_surface::XdgSurface, usize> for Client {
    fn event(c: &mut Self, _: &xdg_surface::XdgSurface, event: xdg_surface::Event, n: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            c.configures.push((*n, serial));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Client {
    fn event(c: &mut Self, _: &wl_pointer::WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_pointer::Event::Enter { surface, .. } => c.pointer_on = Some(surface.id()),
            wl_pointer::Event::Leave { .. } => c.pointer_on = None,
            wl_pointer::Event::Button { serial, state: WEnum::Value(wl_pointer::ButtonState::Pressed), .. } => c.pressed.push((serial, c.pointer_on.clone())),
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Client {
    fn event(c: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => c.keyboard_on = Some(surface.id()),
            wl_keyboard::Event::Leave { .. } => c.keyboard_on = None,
            wl_keyboard::Event::Key { state: WEnum::Value(wl_keyboard::KeyState::Pressed), .. } => c.keyed.push(c.keyboard_on.clone()),
            _ => {}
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

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Client {
    fn event(c: &mut Self, top: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            c.sizes.push((top.id(), width, height));
        }
    }
}

delegate_noop!(Client: ignore xdg_activation_v1::XdgActivationV1);
delegate_noop!(Client: ignore xdg_popup::XdgPopup);
delegate_noop!(Client: xdg_positioner::XdgPositioner);
delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);

struct Window {
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
    /// The size it last drew, in points.
    size: (i32, i32),
}

/// A pop-up of a window, as a menu is.
struct Popup {
    _surface: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    _popup: xdg_popup::XdgPopup,
    _positioner: xdg_positioner::XdgPositioner,
}

struct App {
    conn: Connection,
    queue: EventQueue<Client>,
    client: Client,
    pool: wl_shm_pool::WlShmPool,
    _file: File,
    scale: i32,
    windows: Vec<Window>,
    popups: Vec<Popup>,
    _input: Option<(wl_pointer::WlPointer, wl_keyboard::WlKeyboard)>,
}

/// Room for the largest buffer drawn here.
const POOL: usize = 1280 * 800 * 4;

impl App {
    fn connect(server: &Server, name: &str) -> Self {
        let conn = Connection::from_socket(UnixStream::connect(&server.wayland).expect("connect")).expect("wayland connection");
        let mut queue = conn.new_event_queue::<Client>();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut client = Client::default();
        let _registered = conn.display().sync(&qh, ());
        pump_until(&mut queue, &mut client, "the Wayland registry round trip", |c| c.synced == 1);
        assert!(client.compositor.is_some() && client.shm.is_some() && client.wm.is_some(), "the server's required Wayland globals");
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(server.dir.path().join(format!("{name}.shm"))).unwrap();
        file.set_len(POOL as u64).unwrap();
        let pool = client.shm.as_ref().unwrap().create_pool(file.as_fd(), POOL as i32, &qh, ());
        let input = client.seat.as_ref().map(|seat| (seat.get_pointer(&qh, ()), seat.get_keyboard(&qh, ())));
        let mut app = App { conn, queue, client, pool, _file: file, scale: server.scale(), windows: Vec::new(), popups: Vec::new(), _input: input };
        app.sync();
        app
    }

    /// A window `app_id` (over window `parent` of this app, if any)
    /// opened as apps open them: committed bare, its first configure
    /// answered with its first content, `size` points.
    fn open(&mut self, app_id: &str, size: (i32, i32), parent: Option<usize>) -> usize {
        self.open_with_token(app_id, size, parent, None)
    }

    fn open_with_token(&mut self, app_id: &str, size: (i32, i32), parent: Option<usize>, token: Option<String>) -> usize {
        let n = self.begin(app_id, size, parent, token);
        self.draw(n, size);
        n
    }

    /// A window as [`Self::open_with_token`]'s, before its first content.
    fn begin(&mut self, app_id: &str, size: (i32, i32), parent: Option<usize>, token: Option<String>) -> usize {
        let qh = self.queue.handle();
        let n = self.windows.len();
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = self.client.wm.as_ref().unwrap().get_xdg_surface(&surface, &qh, n);
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_app_id(app_id.into());
        if let Some(p) = parent {
            toplevel.set_parent(Some(&self.windows[p].toplevel));
        }
        surface.set_buffer_scale(self.scale);
        surface.commit();
        pump_until(&mut self.queue, &mut self.client, "the first configure", |c| c.configures.iter().any(|(w, _)| *w == n));
        let serial = self.client.configures.iter().rev().find(|(w, _)| *w == n).unwrap().1;
        self.client.configures.retain(|(w, _)| *w != n);
        xdg.ack_configure(serial);
        if let Some(token) = token {
            self.client.activation.as_ref().unwrap().activate(token, &surface);
        }
        self.windows.push(Window { surface, xdg, toplevel, size });
        self.sync();
        n
    }

    /// Window `n` closed.
    fn close(&mut self, n: usize) {
        let window = &self.windows[n];
        window.toplevel.destroy();
        window.xdg.destroy();
        window.surface.destroy();
        self.sync();
    }

    /// A pop-up of window `n`, `size` points over the middle of its
    /// content. With `grab`, the serial of a press still held, it takes
    /// the keyboard and the pointer as a menu does.
    fn popup(&mut self, n: usize, (w, h): (i32, i32), grab: Option<u32>) -> ObjectId {
        let qh = self.queue.handle();
        let k = 1000 + self.popups.len();
        let wm = self.client.wm.as_ref().unwrap();
        let positioner = wm.create_positioner(&qh, ());
        positioner.set_size(w, h);
        // (No anchor or gravity: centred on the middle of this rectangle.)
        let (pw, ph) = self.windows[n].size;
        positioner.set_anchor_rect(0, 0, pw, ph);
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = wm.get_xdg_surface(&surface, &qh, k);
        let popup = xdg.get_popup(Some(&self.windows[n].xdg), &positioner, &qh, ());
        if let Some(serial) = grab {
            popup.grab(self.client.seat.as_ref().unwrap(), serial);
        }
        surface.set_buffer_scale(self.scale);
        surface.commit();
        pump_until(&mut self.queue, &mut self.client, "the pop-up's first configure", |c| c.configures.iter().any(|(p, _)| *p == k));
        let serial = self.client.configures.iter().rev().find(|(p, _)| *p == k).unwrap().1;
        self.client.configures.retain(|(p, _)| *p != k);
        xdg.ack_configure(serial);
        self.paint(&surface, (w, h));
        self.sync();
        let id = surface.id();
        self.popups.push(Popup { _surface: surface, _xdg: xdg, _popup: popup, _positioner: positioner });
        id
    }

    /// `surface` given a buffer of `size` points, committed.
    fn paint(&self, surface: &wl_surface::WlSurface, (w, h): (i32, i32)) {
        let (bw, bh) = (w * self.scale, h * self.scale);
        assert!((bw * bh * 4) as usize <= POOL, "a buffer bigger than the pool");
        let buffer = self.pool.create_buffer(0, bw, bh, bw * 4, wl_shm::Format::Argb8888, &self.queue.handle(), ());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        buffer.destroy();
    }

    /// Window `n` draws itself at `size` points, as an app sizing itself.
    fn draw(&mut self, n: usize, size: (i32, i32)) {
        self.paint(&self.windows[n].surface, size);
        self.windows[n].size = size;
        self.sync();
        // Moving to a different display can send another configure for
        // the size we just drew. Commit its acknowledgement before
        // reading the settled frame.
        if let Some(&(_, serial)) = self.client.configures.iter().rev().find(|(w, _)| *w == n) {
            self.client.configures.retain(|(w, _)| *w != n);
            self.windows[n].xdg.ack_configure(serial);
            self.windows[n].surface.commit();
            self.sync();
        }
    }

    fn sync(&mut self) {
        let before = self.client.synced;
        let _cb = self.conn.display().sync(&self.queue.handle(), ());
        pump_until(&mut self.queue, &mut self.client, "a round trip", |c| c.synced > before);
    }
}

/// Wait for a protocol event with a hang guard.
fn pump_until(queue: &mut EventQueue<Client>, client: &mut Client, what: &str, done: impl Fn(&Client) -> bool) {
    let deadline = Instant::now() + CONFIGURE_HANG_GUARD;
    loop {
        queue.flush().expect("flush Wayland requests");
        queue.dispatch_pending(client).expect("dispatch Wayland events");
        if done(client) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "hit the Wayland hang guard waiting for {what}");
        if let Some(guard) = queue.prepare_read() {
            let mut fd = libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: fd describes one descriptor held open by the guard.
            let n = unsafe { libc::poll(&mut fd, 1, remaining.as_millis().max(1) as i32) };
            if n > 0 {
                guard.read().expect("read Wayland events");
            } else if n < 0 {
                let e = std::io::Error::last_os_error();
                assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "poll Wayland events: {e}");
            }
        }
    }
}

fn middle(f: &Frame) -> (i32, i32) {
    (f.x + f.width / 2, f.y + f.height / 2)
}

#[test]
#[ignore = "live: headless app_server with Wayland clients"]
fn new_windows_open_where_the_setting_says() {
    let server = Server::start("2560x1600");
    let room = server.room();
    let (mx, my) = middle(&room);
    let size = (room.width / 4, room.height / 4);

    // The default: the cascade from the top left, the second window a
    // step from the first.
    let mut cascade = App::connect(&server, "cascade");
    cascade.open("olo.test.nwp.cascade-1", size, None);
    cascade.open("olo.test.nwp.cascade-2", size, None);
    let (one, two) = (server.frame("olo.test.nwp.cascade-1"), server.frame("olo.test.nwp.cascade-2"));
    assert!(one.x < mx - one.width / 2 && one.y < my - one.height / 2, "the first window opens up and to the left of the middle: {one:?} in {room:?}");
    assert_eq!((two.x, two.y), (one.x + STEP, one.y + STEP), "the second a cascade step from the first");

    server.choose(NewWindowPlace::Center);
    let mut app = App::connect(&server, "middle");

    // In the middle of the screen.
    let first = app.open("olo.test.nwp.first", size, None);
    let a = server.frame("olo.test.nwp.first");
    assert_eq!(middle(&a), (mx, my), "the first new window opens in the middle: {a:?} in {room:?}");

    // Another of the same size: a step down and to the right of it.
    app.open("olo.test.nwp.same", size, None);
    let b = server.frame("olo.test.nwp.same");
    assert_eq!((b.x, b.y), (a.x + STEP, a.y + STEP), "a window of the same size steps off the first: {b:?}");

    // One of another size whose middle would be the first's, then the
    // second's: a step further.
    app.open("olo.test.nwp.wide", (room.width / 3, room.height / 6), None);
    let c = server.frame("olo.test.nwp.wide");
    // The spare point below the odd-height frame belongs below it
    // after both steps too.
    let at = (room.x + (room.width - c.width) / 2, room.y + (room.height - c.height) / 2);
    assert_eq!((c.x, c.y), (at.0 + 2 * STEP, at.1 + 2 * STEP), "a window of another size steps off both: {c:?}");

    // A dialog opens over its window, a quarter of the way down, not in
    // the screen's middle.
    app.open("olo.test.nwp.dialog", (room.width / 8, room.height / 10), Some(first));
    let d = server.frame("olo.test.nwp.dialog");
    // (Within a point: each half rounded down.)
    assert!((middle(&d).0 - middle(&a).0).abs() <= 1, "a dialog is across its window's middle: {d:?} over {a:?}");
    assert!(middle(&d).1 < middle(&a).1, "a dialog sits in its window's upper half, not in the screen's middle: {d:?} over {a:?}");

    // A window that sizes itself after it shows keeps its middle.
    let grows = app.open("olo.test.nwp.grows", (room.width / 5, room.height / 6), None);
    let before = server.frame("olo.test.nwp.grows");
    app.draw(grows, (room.width / 4, room.height / 5));
    let after = server.frame("olo.test.nwp.grows");
    assert!(after.width > before.width && after.height > before.height, "it drew bigger: {before:?} to {after:?}");
    assert_eq!(middle(&after), middle(&before), "a window sizing itself keeps its middle: {before:?} to {after:?}");

    // Moving the window takes precedence over keeping its middle.
    let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no windows") };
    let id = windows.iter().find(|w| w.app_id == "olo.test.nwp.grows").unwrap().id;
    let frame = Frame { x: 92, y: 128, ..after };
    assert!(matches!(server.request(&Request::Place { id, frame }), Reply::Ok));
    // Place sends a configure even when only the position changed.
    app.draw(grows, (room.width / 4, room.height / 5));
    let moved = server.frame("olo.test.nwp.grows");
    assert_eq!((moved.x, moved.y), (92, 128));
    app.draw(grows, (room.width / 5, room.height / 6));
    let smaller = server.frame("olo.test.nwp.grows");
    assert!(smaller.width < moved.width && smaller.height < moved.height);
    assert_eq!((smaller.x, smaller.y), (moved.x, moved.y));
}

#[test]
#[ignore = "live: a fixed Wayland panel and a panel that resizes only across"]
fn place_moves_a_fixed_panel_and_respects_each_size_limit() {
    const ID: &str = "olo.test.nwp.fixed";
    let server = Server::start("2560x1600");
    let mut app = App::connect(&server, "fixed");
    let n = app.begin(ID, (300, 200), None, None);
    let top = app.windows[n].toplevel.clone();
    top.set_min_size(300, 200);
    top.set_max_size(300, 200);
    app.draw(n, (300, 200));
    let first = server.frame(ID);
    let id = server.id(ID);
    let place = |frame| assert!(matches!(server.request(&Request::Place { id, frame }), Reply::Ok));
    let big = Frame { x: 39, y: 41, width: 1010, height: 741 };
    app.client.sizes.clear();
    place(big);
    app.sync();
    // Like a fixed Preferences panel, acknowledge without drawing when
    // the content hasn't changed. No later commit will finish the move.
    if let Some((_, serial)) = app.client.configures.pop() {
        app.windows[n].xdg.ack_configure(serial);
        app.sync();
    }
    let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no windows") };
    let panel = windows.iter().find(|w| w.id == id).unwrap();
    assert_eq!(panel.frame, Some(Frame { x: big.x, y: big.y, ..first }));
    assert!(!panel.settling, "the panel cannot draw the requested size: {:?}", app.client.sizes);

    // The panel can now change width within a range, still at its own height.
    top.set_max_size(420, 200);
    app.draw(n, (300, 200));
    for (asked, width) in [(big, 420), (Frame { width: 1, height: 1, ..big }, 300)] {
        app.client.sizes.clear();
        place(asked);
        app.sync();
        assert_eq!(app.client.sizes, [(top.id(), width, 200)]);
        let (_, serial) = app.client.configures.pop().unwrap();
        app.windows[n].xdg.ack_configure(serial);
        app.draw(n, (width, 200));
        assert_eq!(server.frame(ID).width, first.width + width - 300);
    }

    // The old size still shows while the panel prepares a wider buffer.
    // Placing it back at the old size must cancel that pending resize.
    app.client.sizes.clear();
    place(big);
    app.sync();
    let (_, serial) = app.client.configures.pop().unwrap();
    app.windows[n].xdg.ack_configure(serial);
    app.sync();
    place(first);
    app.sync();
    assert_eq!(app.client.sizes, [(top.id(), 420, 200), (top.id(), 300, 200)]);
    app.draw(n, (300, 200));
    assert_eq!(server.frame(ID), first);
}

#[test]
#[ignore = "live: a Wayland window that sizes itself between two Place requests"]
fn a_repeated_place_resizes_a_window_that_grew_on_its_own() {
    const ID: &str = "olo.test.nwp.grows";
    let server = Server::start("2560x1600");
    let mut app = App::connect(&server, "grows");
    let n = app.open(ID, (300, 200), None);
    let first = server.frame(ID);
    let frame = Frame { x: 92, y: 128, width: first.width - 50, height: first.height - 40 };
    let id = server.id(ID);
    let place = || assert!(matches!(server.request(&Request::Place { id, frame }), Reply::Ok));
    let settling = || {
        let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no windows") };
        windows.iter().find(|w| w.id == id).unwrap().settling
    };
    for attempt in 1..=2 {
        if attempt == 2 {
            // Quick Look takes a new size of its own after a scale change.
            app.draw(n, (340, 220));
            assert!(server.frame(ID).width > first.width);
        }
        app.client.sizes.clear();
        place();
        place(); // The first request is still on its way.
        app.sync();
        assert_eq!(app.client.sizes, [(app.windows[n].toplevel.id(), 250, 160)], "Place {attempt}");
        assert!(settling(), "Place {attempt} still awaits an answer");
        let (_, serial) = app.client.configures.pop().expect("the size has a configure serial");
        app.client.sizes.clear();
        app.windows[n].xdg.ack_configure(serial);
        app.sync();
        place();
        app.sync();
        assert!(app.client.sizes.is_empty(), "the client has acknowledged the size but has yet to draw it");
        assert!(settling(), "Place {attempt} still awaits a buffer");
        app.draw(n, (250, 160));
        assert_eq!(server.frame(ID), frame);
    }
    app.client.sizes.clear();
    place();
    app.sync();
    assert!(app.client.sizes.is_empty(), "the window already fits");
}

#[test]
#[ignore = "live: launch tokens across two headless outputs"]
fn a_launch_uses_the_space_on_its_destination_display() {
    let server = Server::start("2560x1600,3200x1920");
    server.choose(NewWindowPlace::Center);
    let Reply::UsableAreas { mut areas } = server.request(&Request::UsableAreas) else { panic!("no screens") };
    areas.sort_by_key(|a| a.area.x);
    let [left, right] = areas.as_slice() else { panic!("expected two screens") };
    let focus = |screen: &olo_protocol::UsableArea| assert!(matches!(server.request(&Request::FocusDisplay { output: screen.output.clone() }), Reply::Ok));

    // The second screen already has a window in the middle. Start a
    // launch there, then go back to the first screen before it opens.
    focus(right);
    let mut app = App::connect(&server, "launch");
    app.open("occupied", (320, 200), None);
    let (x, y) = middle(&right.area);
    assert_eq!(middle(&server.frame("occupied")), (x, y));
    let pid = std::process::id() as i32;
    let Reply::LaunchActivationToken { token, .. } = server.request(&Request::LaunchActivationToken { pid }) else { panic!("no launch token") };
    focus(left);
    app.open("left", (320, 200), None);
    assert_eq!(middle(&server.frame("left")), middle(&left.area));
    let launched = app.open_with_token("launched", (240, 160), None, Some(token));
    assert_eq!(middle(&server.frame("launched")), (x + STEP, y + STEP));
    app.draw(launched, (360, 240));
    assert_eq!(middle(&server.frame("launched")), (x + STEP, y + STEP));

    // While the next launch is pending, switch the destination to
    // another workspace. The window goes to the one we launched from.
    focus(right);
    let Reply::LaunchActivationToken { token, .. } = server.request(&Request::LaunchActivationToken { pid }) else { panic!("no launch token") };
    let switch = |index| assert!(matches!(server.request(&Request::SwitchWorkspace { index, output: Some(right.output.clone()) }), Reply::Ok));
    switch(1);
    focus(left);
    app.open_with_token("waiting", (220, 140), None, Some(token));
    switch(0);
    assert_eq!(middle(&server.frame("waiting")), (x + 2 * STEP, y + 2 * STEP));
}

#[test]
#[ignore = "live: headless app_server with Wayland clients"]
fn a_display_shrinking_keeps_the_bottom_of_a_dialog_in_reach() {
    let server = Server::start("2560x1600");
    let scale = |factor| {
        let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
        settings.display.scale = factor;
        for display in settings.display.outputs.values_mut() {
            display.scale = None;
        }
        assert!(matches!(server.request(&Request::SetSettings { settings }), Reply::Ok));
    };
    scale(1.);
    let mut app = App::connect(&server, "rescale");
    let owner = app.open("owner", (400, 300), None);
    let dialog = app.open("dialog", (480, 620), Some(owner));
    server.place("dialog", (973, 264));
    app.draw(dialog, (480, 620));
    let before = server.frame("dialog");
    let parent = server.frame("owner");
    scale(2.);
    let room = server.room();
    assert_eq!((room.width, room.height), (1280, 800));
    let after = server.frame("dialog");
    assert_eq!((after.width, after.height), (before.width, before.height));
    assert_eq!((after.x + after.width, after.y + after.height), (room.width, room.height));
    assert_eq!(server.frame("owner"), parent);
}

#[test]
#[ignore = "live: a Wayland dialog loses its parent"]
fn a_dialog_without_its_parent_keeps_its_corner_when_it_grows() {
    let server = Server::start("2560x1600");
    let mut app = App::connect(&server, "dialog");
    let parent = app.open("parent", (480, 320), None);
    // (One untouched, one pressed first: in use, it is still no longer
    // placed by a parent it has lost.)
    for (child, pressed) in [("child", false), ("pressed", true)] {
        let dialog = app.open(child, (160, 100), Some(parent));
        if pressed {
            server.click(child, (80., 50.));
        }
        let before = server.frame(child);
        app.windows[dialog].toplevel.set_parent(None);
        app.draw(dialog, (240, 140));
        let after = server.frame(child);
        assert!(after.width > before.width && after.height > before.height);
        assert_eq!((after.x, after.y), (before.x, before.y), "{child} keeps its corner: {before:?} to {after:?}");
    }
}

/// Where a dialog of `size` opens over window `parent` now (`over_parent`):
/// one opened at that size, read, and closed.
fn placed_over(server: &Server, app: &mut App, parent: usize, size: (i32, i32)) -> Frame {
    let n = app.open("olo.test.use.reference", size, Some(parent));
    let frame = server.frame("olo.test.use.reference");
    app.close(n);
    frame
}

/// Twice a frame's middle across.
fn across(f: &Frame) -> i32 {
    2 * f.x + f.width
}

#[test]
#[ignore = "live: headless app_server with Wayland clients"]
fn a_dialog_keeps_its_top_once_it_is_in_use() {
    // (Two displays side by side, the room the left one's: a dialog in use
    // widened at its right edge stays on the display it was placed on.)
    let server = Server::start("2560x1600,2560x1600");
    let Reply::UsableAreas { areas } = server.request(&Request::UsableAreas) else { panic!("no usable areas") };
    let room = areas.iter().map(|a| a.area).min_by_key(|a| a.x).expect("a display");
    assert!(areas.iter().any(|a| a.area.x == room.x + room.width), "a display right of the room: {areas:?}");
    let mut app = App::connect(&server, "use");
    let parent = app.open("olo.test.use.parent", (640, 400), None);
    let (size, short, tall) = ((200, 150), (200, 90), (200, 210));
    let placed_short = placed_over(&server, &mut app, parent, short);
    let frame = |app_id: &str| server.frame(&format!("olo.test.use.{app_id}"));

    // Nobody has pressed on it or typed in it: placed over its window
    // again at its new size, as today. (A look sized to its picture once
    // loaded stays over its window this way.)
    let untouched = app.open("olo.test.use.untouched", size, Some(parent));
    let before = frame("untouched");
    app.draw(untouched, short);
    let after = frame("untouched");
    assert_ne!(after.y, before.y, "the untouched dialog moved as it changed size: {before:?} to {after:?}");
    assert_eq!(after, placed_short, "an untouched dialog is placed over its window again, as one opened at its new size");

    // Pressed: shorter, taller and wider, its top kept, and its middle
    // across.
    let pressed = app.open("olo.test.use.pressed", size, Some(parent));
    let before = frame("pressed");
    server.click("olo.test.use.pressed", (100., 75.));
    app.sync();
    assert_eq!(app.client.pressed.last().and_then(|p| p.1.clone()), Some(app.windows[pressed].surface.id()), "the press reached the dialog");
    for drawn in [short, tall, (260, 210)] {
        app.draw(pressed, drawn);
        let after = frame("pressed");
        assert_eq!((after.y, across(&after)), (before.y, across(&before)), "a pressed dialog drawn at {drawn:?} keeps its top and middle across: {before:?} to {after:?}");
    }

    // Pressed on its pop-up, a menu over it: the same.
    let menu = app.open("olo.test.use.menu", size, Some(parent));
    let before = frame("menu");
    let popup = app.popup(menu, (100, 50), None);
    server.click("olo.test.use.menu", (100., 75.));
    app.sync();
    assert_eq!(app.client.pressed.last().and_then(|p| p.1.clone()), Some(popup), "the press reached the dialog's pop-up");
    app.draw(menu, short);
    let after = frame("menu");
    assert_eq!((after.x, after.y), (before.x, before.y), "a dialog pressed on its pop-up keeps its top: {before:?} to {after:?}");

    // A key let go of with no press types nothing; a key pressed with the
    // keyboard in it does.
    let typed = app.open("olo.test.use.typed", size, Some(parent));
    app.sync();
    assert_eq!(app.client.keyboard_on, Some(app.windows[typed].surface.id()), "the dialog has the keyboard as it opens");
    server.input(vec![SyntheticEvent::Key { key: KEY_A, pressed: false }]);
    app.draw(typed, short);
    let before = frame("typed");
    assert_eq!(before, placed_short, "a key let go of with no press leaves the dialog placed as today");
    server.input(vec![SyntheticEvent::Key { key: KEY_A, pressed: true }, SyntheticEvent::Key { key: KEY_A, pressed: false }]);
    app.sync();
    assert_eq!(app.client.keyed.last(), Some(&Some(app.windows[typed].surface.id())), "the key went to the dialog");
    app.draw(typed, tall);
    let after = frame("typed");
    assert_eq!((after.x, after.y), (before.x, before.y), "a dialog typed in keeps its top: {before:?} to {after:?}");

    // A key typed in its menu, which took the keyboard with a press held
    // on the window under it: the dialog itself never pressed.
    let menu_typed = app.open("olo.test.use.menu-typed", size, Some(parent));
    let before = frame("menu-typed");
    let under = server.id("olo.test.use.parent");
    server.input(vec![SyntheticEvent::MoveOn { window: under, x: 40., y: 380. }, SyntheticEvent::Button { button: BTN_LEFT, pressed: true }]);
    app.sync();
    let (serial, on) = app.client.pressed.last().cloned().expect("the press held on the window");
    assert_eq!(on, Some(app.windows[parent].surface.id()), "the press held is on the dialog's window, not the dialog");
    let popup = app.popup(menu_typed, (100, 50), Some(serial));
    assert_eq!(app.client.keyboard_on, Some(popup.clone()), "the menu has the keyboard");
    server.input(vec![SyntheticEvent::Key { key: KEY_A, pressed: true }, SyntheticEvent::Key { key: KEY_A, pressed: false }]);
    app.sync();
    assert_eq!(app.client.keyed.last(), Some(&Some(popup)), "the key went to the dialog's menu");
    server.input(vec![SyntheticEvent::Button { button: BTN_LEFT, pressed: false }]);
    app.draw(menu_typed, short);
    let after = frame("menu-typed");
    assert_eq!((after.x, after.y), (before.x, before.y), "a dialog typed in through its menu keeps its top: {before:?} to {after:?}");

    // Moved by hand, then drawn at another size: where it was put, as today.
    let moved = app.open("olo.test.use.moved", size, Some(parent));
    let to = (room.x + 60, room.y + 90);
    server.place("olo.test.use.moved", to);
    // (Place sends a configure even when only the position changed.)
    app.draw(moved, size);
    app.draw(moved, short);
    let after = frame("moved");
    assert_eq!((after.x, after.y), to, "a dialog moved by hand stays where it was put: {after:?}");

    // In use low on the screen, over a window in its corner: grown past the
    // foot of the room, it moves up only as far as that needs, and stays up
    // when it shrinks. Widened past the room's side it is held inside it,
    // and narrowed it goes back to its middle. (Held 8 points inside, as
    // app_server holds every window that changed its size.)
    let low = app.open("olo.test.use.low", (300, 200), None);
    let corner = frame("low");
    server.place("olo.test.use.low", (room.x + room.width - corner.width, room.y + room.height - corner.height));
    app.draw(low, (300, 200));

    // Untouched, and first held against the room's foot or its side as it
    // was placed: made smaller, placed over its window again, as anywhere
    // else on the screen.
    let at_foot = app.open("olo.test.use.at-foot", (150, 200), Some(low));
    let held = frame("at-foot");
    assert_eq!(held.y + held.height, room.y + room.height - MARGIN, "first held against the foot: {held:?}");
    let placed_shorter = placed_over(&server, &mut app, low, (150, 100));
    app.draw(at_foot, (150, 100));
    assert_eq!(frame("at-foot"), placed_shorter, "an untouched dialog first held against the foot is placed over its window again");
    let at_side = app.open("olo.test.use.at-side", (400, 60), Some(low));
    let held = frame("at-side");
    assert_eq!(held.x + held.width, room.x + room.width - MARGIN, "first held against the side: {held:?}");
    let placed_narrower = placed_over(&server, &mut app, low, (200, 60));
    app.draw(at_side, (200, 60));
    assert_eq!(frame("at-side"), placed_narrower, "an untouched dialog first held against the side is placed over its window again");

    let foot = app.open("olo.test.use.foot", (150, 100), Some(low));
    let first = frame("foot");
    server.click("olo.test.use.foot", (75., 50.));
    app.draw(foot, (150, 350));
    let grown = frame("foot");
    assert!(grown.y < first.y, "grown past the foot, it moved up: {first:?} to {grown:?}");
    assert_eq!(grown.y + grown.height, room.y + room.height - MARGIN, "its foot at the room's foot, less app_server's margin: {grown:?} in {room:?}");
    assert!(grown.y >= room.y, "its top in the room: {grown:?} in {room:?}");
    app.draw(foot, (150, 100));
    let shrunk = frame("foot");
    assert_eq!(shrunk.y, grown.y, "shrunk again, it stays where it was moved up to: {shrunk:?}");
    app.draw(foot, (450, 100));
    let wide = frame("foot");
    assert_eq!(wide.x + wide.width, room.x + room.width - MARGIN, "widened past the room's side, held inside it: {wide:?} in {room:?}");
    app.draw(foot, (150, 100));
    let narrow = frame("foot");
    assert_eq!(across(&narrow), across(&first), "narrowed again, back to its middle across: {first:?} to {narrow:?}");
    assert_eq!(narrow.y, grown.y, "its top where it was: {narrow:?}");
}

#[test]
#[ignore = "live: headless app_server with Wayland clients"]
fn a_window_in_the_middle_keeps_its_top_once_it_is_in_use() {
    let server = Server::start("2560x1600");
    server.choose(NewWindowPlace::Center);
    let mut app = App::connect(&server, "middle-use");
    let window = app.open("olo.test.use.middle", (300, 200), None);
    let first = server.frame("olo.test.use.middle");
    app.draw(window, (300, 150));
    let untouched = server.frame("olo.test.use.middle");
    assert_ne!(untouched.y, first.y, "untouched, it moved as it changed size: {first:?} to {untouched:?}");
    assert_eq!(middle(&untouched), middle(&first), "untouched, it keeps its middle, as today: {first:?} to {untouched:?}");
    server.click("olo.test.use.middle", (150., 75.));
    app.draw(window, (300, 250));
    let pressed = server.frame("olo.test.use.middle");
    assert_eq!((pressed.x, pressed.y), (untouched.x, untouched.y), "pressed, it keeps its top and middle across: {untouched:?} to {pressed:?}");
}

#[test]
#[ignore = "live: a launch token and an app's own workspace"]
fn a_handed_token_takes_the_display_to_the_apps_workspace() {
    const ASSIGNED: &str = "olo.test.nwp.assigned";
    let server = Server::start("1280x800");
    let Reply::Settings { mut settings, .. } = server.request(&Request::GetSettings) else { panic!("no settings") };
    settings.tiling.app_workspaces = vec![olo_protocol::AppWorkspace { app_id: ASSIGNED.into(), workspace: 2 }];
    assert!(matches!(server.request(&Request::SetSettings { settings }), Reply::Ok));
    let current = || match server.request(&Request::Workspaces) {
        Reply::Workspaces { current, .. } => current,
        other => panic!("no workspaces: {other:?}"),
    };
    let token = || match server.request(&Request::ActivationToken) {
        Reply::ActivationToken { token } => Some(token),
        other => panic!("no token: {other:?}"),
    };
    let mut here = App::connect(&server, "here");
    here.open("olo.test.nwp.here", (300, 200), None);

    // Started with no click behind it: the window waits on its workspace.
    App::connect(&server, "quiet").open(ASSIGNED, (300, 200), None);
    assert_eq!(current(), 0);

    // A window clicked while the program is starting: the display stays
    // with it.
    let mut slow = App::connect(&server, "slow");
    let window = slow.begin(ASSIGNED, (300, 200), None, token());
    server.click("olo.test.nwp.here", (150., 100.));
    slow.draw(window, (300, 200));
    assert_eq!(current(), 0);

    // Started from a notification's action, say: the display follows.
    let shown = token();
    let mut asked = App::connect(&server, "asked");
    asked.open_with_token(ASSIGNED, (300, 200), None, shown.clone());
    assert_eq!(current(), 2);

    // The token is spent. A program that was started with it hands it on
    // in its environment, and a child that sends it later does nothing.
    assert!(matches!(server.request(&Request::SwitchWorkspace { index: 0, output: None }), Reply::Ok));
    asked.open_with_token(ASSIGNED, (300, 200), None, shown);
    assert_eq!(current(), 0);

    // A desktop launch's token (from Deskbar, say) leaves the display alone.
    let app = olo_protocol::launch::DesktopApp { id: ASSIGNED.into(), startup_wm_class: None };
    let Reply::ActivationToken { token } = server.request(&Request::DesktopActivationToken { app }) else { panic!("no desktop token") };
    App::connect(&server, "launched").open_with_token(ASSIGNED, (300, 200), None, Some(token));
    assert_eq!(current(), 0);
}
