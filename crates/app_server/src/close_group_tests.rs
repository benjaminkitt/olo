//! Deskbar's Close All passes its windows as one act (close_group.rs),
//! driven over the IPC socket as Deskbar drives it. Each program here is
//! a Wayland client of its own with several windows: one that takes the
//! request as one (`olo_close_group_v1`, as Olo's kit does) or one from
//! before it, which takes only `xdg_toplevel.close`.

use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::time::Instant;

use olo_protocol::{Reply, Request};
use smithay::reexports::wayland_server::Resource as _;
use smithay::utils::IsAlive as _;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use super::{Rig, isolated};
use crate::{
    state::ClientState,
    test_panels::{HANG_GUARD, HEIGHT, WIDTH, ready},
};

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod wire {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-close-group-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../interface/protocols/olo-close-group-v1.xml");
}

use wire::olo_close_group_manager_v1::{self as group, OloCloseGroupManagerV1};

#[derive(Default)]
struct Heard {
    /// Binds `olo_close_group_manager_v1`, as Olo's kit does.
    takes_groups: bool,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    window_controls: Vec<u32>,
    manager: Option<OloCloseGroupManagerV1>,
    synced: usize,
    /// Each window's surface, by the window's number.
    surfaces: Vec<wl_surface::WlSurface>,
    /// `xdg_toplevel.close` heard, by the window's number.
    closes: Vec<usize>,
    /// The windows of the request being heard, then each one heard whole.
    window_events: Vec<usize>,
    groups: Vec<Vec<usize>>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Heard {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => c.shell = Some(registry.bind(name, version.min(5), qh, ())),
                "olo_close_group_manager_v1" if c.takes_groups => c.manager = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<OloCloseGroupManagerV1, ()> for Heard {
    fn event(c: &mut Self, _: &OloCloseGroupManagerV1, event: group::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            group::Event::Window { surface } => {
                let n = c.surfaces.iter().position(|s| *s == surface).expect("a window of this program's");
                c.window_events.push(n);
            }
            group::Event::Close => c.groups.push(std::mem::take(&mut c.window_events)),
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Heard {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        c.synced += 1;
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Heard {
    fn event(_: &mut Self, shell: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, wl_surface::WlSurface> for Heard {
    fn event(c: &mut Self, xdg: &xdg_surface::XdgSurface, event: xdg_surface::Event, surface: &wl_surface::WlSurface, _: &Connection, qh: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            let file = tempfile::tempfile().unwrap();
            let size = WIDTH * HEIGHT * 4;
            file.set_len(size as u64).unwrap();
            let pool = c.shm.as_ref().unwrap().create_pool(file.as_fd(), size, qh, ());
            let buffer = pool.create_buffer(0, WIDTH, HEIGHT, WIDTH * 4, wl_shm::Format::Xrgb8888, qh, ());
            surface.attach(Some(&buffer), 0, 0);
            surface.commit();
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, usize> for Heard {
    fn event(c: &mut Self, _: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, n: &usize, _: &Connection, _: &QueueHandle<Self>) {
        match event {
            xdg_toplevel::Event::Close => c.closes[*n] += 1,
            xdg_toplevel::Event::WmCapabilities { capabilities } => {
                c.window_controls = capabilities.as_chunks::<4>().0.iter().map(|b| u32::from_ne_bytes(*b)).collect();
            }
            _ => {}
        }
    }
}

delegate_noop!(Heard: ignore wl_compositor::WlCompositor);
delegate_noop!(Heard: ignore wl_shm::WlShm);
delegate_noop!(Heard: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Heard: ignore wl_buffer::WlBuffer);
delegate_noop!(Heard: ignore wl_surface::WlSurface);

/// One program: a Wayland connection, its windows and what they heard.
struct Program {
    app_id: &'static str,
    connection: Connection,
    queue: EventQueue<Heard>,
    heard: Heard,
    windows: Vec<(xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel)>,
}

impl Program {
    fn connect(rig: &mut Rig, app_id: &'static str, takes_groups: bool) -> Self {
        let (server, peer) = UnixStream::pair().unwrap();
        rig.state.display_handle.insert_client(server, std::sync::Arc::new(ClientState::default())).unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let queue = connection.new_event_queue();
        let _registry = connection.display().get_registry(&queue.handle(), ());
        let mut program = Program { app_id, connection, queue, heard: Heard { takes_groups, ..Heard::default() }, windows: Vec::new() };
        program.sync(rig);
        assert_eq!(program.heard.manager.is_some(), takes_groups, "the program found the close-group global as it should");
        program
    }

    /// A new window of the program's, drawn and mapped: app_server's id
    /// for it.
    fn open(&mut self, rig: &mut Rig) -> u64 {
        let qh = self.queue.handle();
        let n = self.windows.len();
        let surface = self.heard.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = self.heard.shell.as_ref().unwrap().get_xdg_surface(&surface, &qh, surface.clone());
        let toplevel = xdg.get_toplevel(&qh, n);
        toplevel.set_app_id(self.app_id.into());
        toplevel.set_title(format!("{} {n}", self.app_id));
        surface.commit();
        let protocol_id = surface.id().protocol_id();
        self.heard.surfaces.push(surface);
        self.heard.closes.push(0);
        self.windows.push((xdg, toplevel));
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            self.sync(rig);
            let mapped = rig.state.space.elements().find(|w| {
                w.app_id() == self.app_id && w.wl_surface().is_some_and(|s| s.id().protocol_id() == protocol_id) && w.content_size().w > 0 && w.content_size().h > 0
            });
            if let Some(w) = mapped {
                return w.id();
            }
            assert!(Instant::now() < deadline, "hit the hang guard waiting for {} {n} to map", self.app_id);
        }
    }

    fn sync(&mut self, rig: &mut Rig) {
        let before = self.heard.synced;
        let _callback = self.connection.display().sync(&self.queue.handle(), ());
        let deadline = Instant::now() + HANG_GUARD;
        while self.heard.synced == before {
            self.queue.flush().unwrap();
            rig.step();
            if let Some(guard) = self.queue.prepare_read()
                && ready(guard.connection_fd().as_raw_fd(), 0)
            {
                guard.read().unwrap();
            }
            self.queue.dispatch_pending(&mut self.heard).unwrap();
            assert!(Instant::now() < deadline, "hit the Wayland round-trip hang guard");
        }
    }

    /// The close-group requests heard since last asked (each its windows
    /// by number), and the `xdg_toplevel.close` each window has heard.
    fn heard(&mut self, rig: &mut Rig) -> (Vec<Vec<usize>>, Vec<usize>) {
        self.sync(rig);
        assert!(self.heard.window_events.is_empty(), "a request's windows came without its close");
        (std::mem::take(&mut self.heard.groups), self.heard.closes.clone())
    }
}

#[test]
fn a_client_drawing_its_own_frame_is_not_promised_a_window_menu() {
    isolated("input_handler::touch_input_tests::close_group_tests::a_client_drawing_its_own_frame_is_not_promised_a_window_menu", || {
        use xdg_toplevel::WmCapabilities;
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.own-frame", false);
        let back = app.open(&mut rig);
        let front = app.open(&mut rig);
        rig.request_ok(Request::Activate { id: front });
        let offered = &app.heard.window_controls;
        assert!(offered.contains(&(WmCapabilities::Fullscreen as u32)));
        assert!(offered.contains(&(WmCapabilities::Maximize as u32)));
        assert!(offered.contains(&(WmCapabilities::Minimize as u32)));
        assert_eq!(rig.state.focused_window().map(|w| w.id()), Some(front));
        app.windows[1].1.set_minimized();
        app.sync(&mut rig);
        let (Reply::Windows { windows }, _) = rig.ask(&Request::ListWindows) else { panic!("no window list") };
        assert!(windows.iter().any(|w| w.id == front && w.minimized && !w.focused), "set_minimized left the window showing");
        assert!(windows.iter().any(|w| w.id == back && !w.minimized && w.focused), "the other window did not get the keyboard");
        assert!(!app.heard.window_controls.contains(&(WmCapabilities::WindowMenu as u32)), "the compositor ignores show_window_menu");
    });
}

/// A workspace's Close All names windows of several programs, mixed. Each
/// program that takes the request gets its own windows of the act as one
/// request, in the act's order, and no close of its own for any of them:
/// an app can ask once about all of its unsaved work, and its answer is
/// its own. A program from before the request gets a close for each of
/// its windows, as Close gives it. An app row's Close All is the case of
/// one program.
#[test]
fn close_all_gives_each_program_its_own_windows_as_one_request() {
    isolated("input_handler::touch_input_tests::close_group_tests::close_all_gives_each_program_its_own_windows_as_one_request", || {
        let mut rig = Rig::start();
        let mut edit = Program::connect(&mut rig, "olo.test.edit", true);
        let mut mail = Program::connect(&mut rig, "olo.test.mail", true);
        let mut older = Program::connect(&mut rig, "olo.test.older", false);
        let (e0, e1, m0) = (edit.open(&mut rig), edit.open(&mut rig), mail.open(&mut rig));
        let (o0, o1) = (older.open(&mut rig), older.open(&mut rig));

        rig.request_ok(Request::CloseAll { ids: vec![e1, o0, m0, e0, o1] });
        assert_eq!(edit.heard(&mut rig), (vec![vec![1, 0]], vec![0, 0]), "the editor's two windows came as one request, in the act's order");
        assert_eq!(mail.heard(&mut rig), (vec![vec![0]], vec![0]), "Mail's window came as a request of its own");
        assert_eq!(older.heard(&mut rig), (vec![], vec![1, 1]), "the older program had each window closed by itself");

        // Mail closes its window, minimized, keeping its surface; the
        // editor keeps both (its person said Cancel). Neither waited for
        // the other.
        rig.request_ok(Request::Minimize { id: m0 });
        let (xdg, toplevel) = mail.windows.pop().unwrap();
        toplevel.destroy();
        xdg.destroy();
        mail.sync(&mut rig);
        assert!(rig.state.window_by_id(m0).is_some_and(|w| !w.alive()), "Mail's closed window is still parked until the next tick, the case this covers");
        let (reply, _) = rig.ask(&Request::Close { id: m0 });
        assert!(matches!(&reply, Reply::Error { message } if message == "no such window"), "Close on a window Mail already closed: {reply:?}");
        let open = |rig: &Rig, id: u64| rig.state.window_by_id(id).is_some_and(|w| w.alive());
        assert!(!open(&rig, m0) && open(&rig, e0) && open(&rig, e1), "one app's Cancel held another's windows");

        // An app row's Close All of the editor alone, with the window that
        // closed meanwhile named too (and the editor's first twice): the
        // open ones come as one request, each once, and Mail hears nothing.
        rig.request_ok(Request::CloseAll { ids: vec![e0, m0, e1, e0] });
        assert_eq!(edit.heard(&mut rig), (vec![vec![0, 1]], vec![0, 0]));
        assert_eq!(mail.heard(&mut rig), (vec![], vec![0]), "Mail was asked to close a window it had closed");
        // Only the closed window: no window to close.
        let (reply, _) = rig.ask(&Request::CloseAll { ids: vec![m0] });
        assert!(matches!(&reply, Reply::Error { message } if message == "no such window"), "a Close All of closed windows only: {reply:?}");
        assert_eq!(mail.heard(&mut rig), (vec![], vec![0]));
    });
}

/// A close of one window stays a close of its own, for a program that
/// takes Close All as one request too: two closes in a row are never put
/// together. A program that let go of its manager has each window closed
/// by itself again.
#[test]
fn a_close_of_one_window_stays_its_own() {
    isolated("input_handler::touch_input_tests::close_group_tests::a_close_of_one_window_stays_its_own", || {
        let mut rig = Rig::start();
        let mut edit = Program::connect(&mut rig, "olo.test.edit", true);
        let (e0, e1) = (edit.open(&mut rig), edit.open(&mut rig));

        rig.request_ok(Request::Close { id: e0 });
        rig.request_ok(Request::Close { id: e1 });
        assert_eq!(edit.heard(&mut rig), (vec![], vec![1, 1]), "each Close reached its window alone");

        edit.heard.manager.take().unwrap().destroy();
        edit.sync(&mut rig);
        rig.request_ok(Request::CloseAll { ids: vec![e0, e1] });
        assert_eq!(edit.heard(&mut rig), (vec![], vec![2, 2]), "Close All went to a manager the program had let go of");
    });
}

#[test]
fn a_second_window_cannot_finish_a_hidden_or_closed_windows_click() {
    use crate::state::{felt_framed, felt_shown};
    use olo_protocol::SyntheticEvent as S;

    isolated("input_handler::touch_input_tests::close_group_tests::a_second_window_cannot_finish_a_hidden_or_closed_windows_click", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.activity", false);
        let main = app.open(&mut rig);
        let inspector = app.open(&mut rig);
        let place = |rig: &mut Rig, id, x| {
            let w = rig.state.window_by_id(id).unwrap();
            rig.state.space.map_element(w, (x, 0), false);
        };
        place(&mut rig, main, WIDTH + 24);
        place(&mut rig, inspector, -24);
        rig.state.space.refresh();
        rig.request_ok(Request::Activate { id: inspector });
        app.sync(&mut rig);
        app.sync(&mut rig);
        let click = |rig: &mut Rig| {
            let button = |pressed| S::ButtonOn { window: inspector, button: 0x110, pressed };
            rig.request_ok(Request::Synthetic { events: vec![S::MoveOn { window: inspector, x: 120., y: 120. }, button(true), button(false)] });
        };
        let frame = |rig: &mut Rig, panel: usize| {
            rig.state.space.refresh();
            felt_framed(&mut rig.state.felt, &rig.state.space, &rig.panels[panel]);
            felt_shown(&mut rig.state.felt, &rig.panels[panel]);
        };
        let count = |rig: &mut Rig| {
            let Reply::Timings { timings } = rig.ask(&Request::Timings { quiet: true }).0 else { panic!("missing timings") };
            timings.felt.len()
        };

        click(&mut rig);
        rig.request_ok(Request::Minimize { id: inspector });
        app.heard.surfaces[0].commit();
        app.sync(&mut rig);
        frame(&mut rig, 1);
        assert_eq!(count(&mut rig), 0, "the main window drew while the inspector was hidden");
        rig.request_ok(Request::Activate { id: inspector });
        app.sync(&mut rig);
        app.sync(&mut rig);
        frame(&mut rig, 0);
        assert_eq!(count(&mut rig), 0, "restoring the inspector finished its old click");

        click(&mut rig);
        app.heard.surfaces[0].commit();
        app.sync(&mut rig);
        frame(&mut rig, 0);
        assert_eq!(count(&mut rig), 0, "only the main window committed");
        app.heard.surfaces[1].commit();
        app.sync(&mut rig);
        frame(&mut rig, 1);
        assert_eq!(count(&mut rig), 0, "only the main window reached the display");
        frame(&mut rig, 0);
        assert_eq!(count(&mut rig), 1, "the clicked inspector reached the display");

        click(&mut rig);
        let (xdg, toplevel) = app.windows.pop().unwrap();
        toplevel.destroy();
        xdg.destroy();
        app.heard.surfaces[0].commit();
        app.sync(&mut rig);
        frame(&mut rig, 1);
        assert_eq!(count(&mut rig), 1, "the inspector closed before its answer");
    });
}
