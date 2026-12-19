//! Several windows of a program raised as one act (raise_group.rs), as
//! Tracker raises a window for each folder of a reveal: the first in
//! front with the keyboard, each other directly under the one before
//! it. Each program here is a Wayland client of its own; Tracker's
//! stand-in takes `olo_raise_group_v1` as Olo's kit does, and makes its
//! windows' surfaces in the order a race between their loopers could.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use olo_protocol::{AppWorkspace, Reply, Request, Shortcut, WindowingMode};
use smithay::reexports::wayland_server::{Resource as _, backend::ClientId};
use smithay::wayland::security_context::SecurityContext;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface},
};
use wayland_protocols::xdg::decoration::zv1::client::{zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1};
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
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-raise-group-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../interface/protocols/olo-raise-group-v1.xml");
}

use wire::{olo_raise_group_manager_v1::OloRaiseGroupManagerV1, olo_raise_group_v1::OloRaiseGroupV1};

#[derive(Default)]
struct Heard {
    /// Binds `olo_raise_group_manager_v1`, as Olo's kit does.
    raises: bool,
    /// app_server offered `olo_raise_group_manager_v1`.
    offered: bool,
    /// Draws a new window only when told (`Program::draw`), not at its
    /// first configure: a group's `done` can come before its windows
    /// have drawn, as it does from Olo's kit.
    hold: bool,
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    /// Server-side decorations: a window with a tab, which can be in a
    /// group of tabs.
    decorations: Option<ZxdgDecorationManagerV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    manager: Option<OloRaiseGroupManagerV1>,
    synced: usize,
    /// Each surface made, by its number.
    surfaces: Vec<wl_surface::WlSurface>,
    /// The surfaces given the keyboard, by number, in turn.
    entered: Vec<usize>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Heard {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_subcompositor" => c.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" => {
                    let _: wl_seat::WlSeat = registry.bind(name, version.min(5), qh, ());
                }
                "xdg_wm_base" => c.shell = Some(registry.bind(name, 1, qh, ())),
                "zxdg_decoration_manager_v1" => c.decorations = Some(registry.bind(name, 1, qh, ())),
                "olo_raise_group_manager_v1" => {
                    c.offered = true;
                    if c.raises {
                        c.manager = Some(registry.bind(name, 1, qh, ()));
                    }
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Heard {
    fn event(c: &mut Self, seat: &wl_seat::WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: wayland_client::WEnum::Value(caps) } = event
            && c.keyboard.is_none()
            && caps.contains(wl_seat::Capability::Keyboard)
        {
            c.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Heard {
    fn event(c: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_keyboard::Event::Enter { surface, .. } = event {
            let n = c.surfaces.iter().position(|s| *s == surface).expect("a surface of this program's");
            c.entered.push(n);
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
            if !c.hold {
                c.paint(surface, qh);
            }
        }
    }
}

impl Heard {
    fn paint(&self, surface: &wl_surface::WlSurface, qh: &QueueHandle<Self>) {
        let file = tempfile::tempfile().unwrap();
        let size = WIDTH * HEIGHT * 4;
        file.set_len(size as u64).unwrap();
        let pool = self.shm.as_ref().unwrap().create_pool(file.as_fd(), size, qh, ());
        let buffer = pool.create_buffer(0, WIDTH / 2, HEIGHT / 2, WIDTH * 4, wl_shm::Format::Xrgb8888, qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
    }
}

delegate_noop!(Heard: ignore wl_compositor::WlCompositor);
delegate_noop!(Heard: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Heard: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Heard: ignore wl_shm::WlShm);
delegate_noop!(Heard: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Heard: ignore wl_buffer::WlBuffer);
delegate_noop!(Heard: ignore wl_surface::WlSurface);
delegate_noop!(Heard: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Heard: ignore ZxdgDecorationManagerV1);
delegate_noop!(Heard: ignore ZxdgToplevelDecorationV1);
delegate_noop!(Heard: ignore OloRaiseGroupManagerV1);
delegate_noop!(Heard: ignore OloRaiseGroupV1);

/// One program: a Wayland connection, its surfaces and what it heard.
struct Program {
    app_id: &'static str,
    /// Its client, as app_server knows it.
    client: ClientId,
    connection: Connection,
    queue: EventQueue<Heard>,
    heard: Heard,
    /// Each surface given a toplevel, by its number, kept until closed.
    windows: HashMap<usize, (xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel, ZxdgToplevelDecorationV1)>,
    /// The order of the last group it made.
    order: u32,
}

impl Program {
    /// A program; one of Olo's own (`raises`) is offered the raise-group
    /// global and takes it.
    fn connect(rig: &mut Rig, app_id: &'static str, raises: bool) -> Self {
        Self::connect_as(rig, app_id, ClientState { ours: raises.into(), ..ClientState::default() }, raises)
    }

    /// A program connected as `state` says, offered the raise-group
    /// global or not as `offered` says (and taking it when it is).
    fn connect_as(rig: &mut Rig, app_id: &'static str, state: ClientState, offered: bool) -> Self {
        let (server, peer) = UnixStream::pair().unwrap();
        let client = rig.state.display_handle.insert_client(server, std::sync::Arc::new(state)).unwrap().id();
        let connection = Connection::from_socket(peer).unwrap();
        let queue = connection.new_event_queue();
        let _registry = connection.display().get_registry(&queue.handle(), ());
        let mut program = Program { app_id, client, connection, queue, heard: Heard { raises: offered, ..Heard::default() }, windows: HashMap::new(), order: 0 };
        program.sync(rig);
        program.sync(rig);
        assert_eq!(program.heard.offered, offered, "{app_id} was offered the raise-group global, or not, as it should be");
        assert!(program.heard.keyboard.is_some(), "the program has the seat's keyboard");
        program
    }

    /// Whether `surface` is this program's surface `n`.
    fn is(&self, surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface, n: usize) -> bool {
        surface.id().protocol_id() == self.heard.surfaces[n].id().protocol_id() && surface.client().is_some_and(|c| c.id() == self.client)
    }

    /// A new surface with no role yet: its number.
    fn surface(&mut self) -> usize {
        let surface = self.heard.compositor.as_ref().unwrap().create_surface(&self.queue.handle(), ());
        self.heard.surfaces.push(surface);
        self.heard.surfaces.len() - 1
    }

    /// Surface `n` made a window, drawn and mapped: app_server's id for
    /// it.
    fn make(&mut self, rig: &mut Rig, n: usize) -> u64 {
        self.begin(rig, n);
        self.drawn(rig, n)
    }

    /// Surface `n` given its toplevel (titled "APP_ID n"), committed and
    /// heard by app_server: its id for it. It draws at its first
    /// configure, or (held) when told.
    fn begin(&mut self, rig: &mut Rig, n: usize) -> u64 {
        self.begin_child(rig, n, None)
    }

    /// As `begin`, a child of this program's window `parent` (a sheet or
    /// a dialog) if one is named.
    fn begin_child(&mut self, rig: &mut Rig, n: usize, parent: Option<usize>) -> u64 {
        let qh = self.queue.handle();
        let surface = self.heard.surfaces[n].clone();
        let xdg = self.heard.shell.as_ref().unwrap().get_xdg_surface(&surface, &qh, surface.clone());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_app_id(self.app_id.into());
        toplevel.set_title(format!("{} {n}", self.app_id));
        if let Some(parent) = parent {
            toplevel.set_parent(Some(&self.windows[&parent].1));
        }
        let decoration = self.heard.decorations.as_ref().unwrap().get_toplevel_decoration(&toplevel, &qh, ());
        surface.commit();
        self.windows.insert(n, (xdg, toplevel, decoration));
        self.sync(rig);
        let id = rig.state.all_windows().iter().find(|w| w.wl_surface().is_some_and(|s| self.is(&s, n))).map(|w| w.id());
        id.expect("app_server made the window")
    }

    /// Window `n` closed by its program: its toplevel and surface
    /// destroyed.
    fn close(&mut self, rig: &mut Rig, n: usize) {
        let (xdg, toplevel, decoration) = self.windows.remove(&n).expect("an open window");
        decoration.destroy();
        toplevel.destroy();
        xdg.destroy();
        self.heard.surfaces[n].destroy();
        self.sync(rig);
    }

    /// Held surface `n` drawn now, and its first content placed.
    fn draw(&mut self, rig: &mut Rig, n: usize) {
        self.heard.paint(&self.heard.surfaces[n], &self.queue.handle());
        self.sync(rig);
    }

    /// Waits for surface `n`'s window to show its content: its id.
    fn drawn(&mut self, rig: &mut Rig, n: usize) -> u64 {
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            self.sync(rig);
            let mapped = rig.state.space.elements().find(|w| w.wl_surface().is_some_and(|s| self.is(&s, n)) && w.content_size().w > 0 && w.content_size().h > 0);
            if let Some(w) = mapped {
                return w.id();
            }
            assert!(Instant::now() < deadline, "hit the hang guard waiting for {} {n} to map", self.app_id);
        }
    }

    /// The program gone, its windows with it.
    fn quit(self, rig: &mut Rig) {
        let app_id = self.app_id;
        drop(self);
        let deadline = Instant::now() + HANG_GUARD;
        while rig.state.all_windows().iter().any(|w| w.app_id() == app_id) {
            rig.step();
            assert!(Instant::now() < deadline, "hit the hang guard waiting for {app_id}'s windows to go");
        }
    }

    /// A new window, made at once (not in a group).
    fn open(&mut self, rig: &mut Rig) -> u64 {
        let n = self.surface();
        self.make(rig, n)
    }

    /// A new group, asked for after every one before it.
    fn group(&mut self) -> OloRaiseGroupV1 {
        self.order += 1;
        self.group_of_order(self.order)
    }

    /// A group of `order`: one the program asked for before others, when
    /// that is lower than theirs.
    fn group_of_order(&mut self, order: u32) -> OloRaiseGroupV1 {
        self.heard.manager.as_ref().unwrap().get_raise_group(order, &self.queue.handle(), ())
    }

    fn add(&self, group: &OloRaiseGroupV1, n: usize, place: u32) {
        group.add(&self.heard.surfaces[n], place);
    }

    /// The surfaces given the keyboard since last asked, by number.
    fn entered(&mut self, rig: &mut Rig) -> Vec<usize> {
        self.sync(rig);
        std::mem::take(&mut self.heard.entered)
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
}

/// The windows on screen, front first.
fn front(rig: &Rig) -> Vec<u64> {
    rig.state.space.elements().rev().map(|w| w.id()).collect()
}

/// The `n` front windows, or as many as there are.
fn top(rig: &Rig, n: usize) -> Vec<u64> {
    front(rig).into_iter().take(n).collect()
}

fn focused(rig: &Rig) -> Option<u64> {
    rig.state.focused_window().map(|w| w.id())
}

/// A turn of app_server's upkeep now (groups, Focus), not when its time
/// next comes.
fn tick(rig: &mut Rig) {
    rig.state.last_tick = None;
    rig.state.tick();
}

fn window(rig: &Rig, id: u64) -> crate::shell::WindowElement {
    rig.state.window_by_id(id).expect("a window of the test's")
}

/// Whether window `id` is the active one: drawn so, and its client told
/// so (`WindowElement::set_activate`).
fn active(rig: &Rig, id: u64) -> bool {
    window(rig, id).decoration().focused
}

/// What `list_windows` says of the windows on screen, front first, and
/// the workspace shown: the record of a case for its designer.
fn record(rig: &mut Rig, case: &str) {
    let (Reply::Windows { windows }, _) = rig.ask(&Request::ListWindows) else { panic!("no window list") };
    let (Reply::Workspaces { current, .. }, _) = rig.ask(&Request::Workspaces) else { panic!("no workspaces") };
    let mut shown: Vec<_> = windows.iter().filter_map(|w| Some((w.stack?, w))).collect();
    shown.sort_by_key(|(stack, _)| *stack);
    println!("RECORD {case}: workspace {current} shown");
    for (stack, w) in shown {
        println!("RECORD   stack {stack}: {} (workspace {}){}", w.title, w.workspace, if w.focused { ", keyboard" } else { "" });
    }
}

/// A group's new windows come up in the order of their places whatever
/// order their surfaces came in: the front one with the keyboard, the
/// others under it without it, never having had it on the way (each
/// opened behind, under the window with the keyboard then). With no
/// window to go under, a later one opens in front, still without it.
/// Only Olo's own programs connected straight to app_server are offered
/// the protocol: not another program, nor one of Olo's through
/// olo-wlproxy or with a security context.
#[test]
fn a_group_of_new_windows_comes_up_in_order_whatever_order_they_came_in() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_group_of_new_windows_comes_up_in_order_whatever_order_they_came_in", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let ours = || ClientState { ours: true.into(), ..ClientState::default() };
        Program::connect_as(&mut rig, "olo.test.proxied", ClientState { proxied: true, ..ours() }, false);
        let sandbox = SecurityContext { sandbox_engine: Some("org.flatpak".into()), app_id: None, instance_id: None, creator_client_id: tracker.client.clone() };
        Program::connect_as(&mut rig, "olo.test.sandboxed", ClientState { security_context: Some(sandbox), ..ours() }, false);
        // (Tracker's windows each on their own here: groups of tabs are
        // the next test's.)
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());

        // Nothing has the keyboard: the second window opens in front
        // without it, then the first takes it.
        let first = tracker.group();
        let (x, w) = (tracker.surface(), tracker.surface());
        tracker.add(&first, x, 1);
        let x_id = tracker.make(&mut rig, x);
        assert_eq!((front(&rig), focused(&rig)), (vec![x_id], None), "a later window took the keyboard nothing had");
        tracker.add(&first, w, 0);
        let w_id = tracker.make(&mut rig, w);
        first.done();
        tracker.sync(&mut rig);
        assert_eq!((front(&rig), focused(&rig)), (vec![w_id, x_id], Some(w_id)));
        assert_eq!(tracker.entered(&mut rig), vec![w]);

        // Another app's window has the keyboard. A reveal of three new
        // folder windows whose surfaces came second, first, third.
        let o = other.open(&mut rig);
        let act = tracker.group();
        let (b, a, c) = (tracker.surface(), tracker.surface(), tracker.surface());
        tracker.add(&act, b, 1);
        let b_id = tracker.make(&mut rig, b);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![o, b_id], Some(o)), "the second window opened in front of the one with the keyboard");
        tracker.add(&act, a, 0);
        let a_id = tracker.make(&mut rig, a);
        tracker.add(&act, c, 2);
        let c_id = tracker.make(&mut rig, c);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![a_id, c_id], Some(a_id)), "the third window opened in front of the first");
        act.done();
        tracker.sync(&mut rig);
        assert_eq!((front(&rig), focused(&rig)), (vec![a_id, b_id, c_id, o, w_id, x_id], Some(a_id)));
        assert_eq!(tracker.entered(&mut rig), vec![a], "a later window had the keyboard on the way");
    });
}

/// A group of open windows: the first restored with the keyboard as an
/// activation restores it, each other brought up directly under the one
/// before it without the keyboard, from minimized too, and the first the
/// front tab of their group of tabs. One on a workspace its display
/// isn't showing stays there, and the display stays where it is. A
/// surface added twice keeps its last place; one destroyed, one never
/// made a window and one of another role are left out, and the act is
/// done all the same. With the first on another workspace, the display
/// goes there, and the keyboard goes straight to the first, not on the
/// way to the window in front there.
#[test]
fn a_group_brings_open_windows_up_without_the_keyboard() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_group_brings_open_windows_up_without_the_keyboard", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let ids: Vec<u64> = (0..4).map(|_| tracker.open(&mut rig)).collect();
        let (a, b, c, d) = (0, 1, 2, 3);
        let o = other.open(&mut rig);
        tick(&mut rig);
        rig.request_ok(Request::Minimize { id: ids[b] });
        rig.request_ok(Request::MoveToWorkspace { id: ids[d], index: 1, output: None });
        tick(&mut rig);
        assert_eq!(front(&rig)[0], o, "another app's window in front before the act");
        let display = rig.state.display_of(&window(&rig, o)).unwrap();
        tracker.entered(&mut rig);

        let act = tracker.group();
        let (gone, unmade, sub) = (tracker.surface(), tracker.surface(), tracker.surface());
        let _subsurface = tracker.heard.subcompositor.as_ref().unwrap().get_subsurface(&tracker.heard.surfaces[sub], &tracker.heard.surfaces[a], &tracker.queue.handle(), ());
        tracker.add(&act, c, 1);
        tracker.add(&act, b, 2);
        tracker.add(&act, d, 3);
        tracker.add(&act, c, 4);
        tracker.add(&act, a, 0);
        tracker.add(&act, gone, 5);
        tracker.heard.surfaces[gone].destroy();
        tracker.add(&act, unmade, 6);
        tracker.add(&act, sub, 7);
        act.done();
        tracker.sync(&mut rig);
        tick(&mut rig);

        assert_eq!((front(&rig), focused(&rig)), (vec![ids[a], ids[b], ids[c], o], Some(ids[a])), "the act's windows in order, C at its last place");
        assert!(!window(&rig, ids[b]).meta().minimized.get(), "the minimized window was left minimized");
        assert!(rig.state.space.element_location(&window(&rig, ids[d])).is_none(), "the window on another workspace was brought here");
        assert_eq!(rig.state.showing(&display), 0, "the display went to the other workspace");
        assert_eq!(tracker.entered(&mut rig), vec![a], "a later window had the keyboard on the way");
        let behind = |id: u64| rig.state.behind_in_group(&window(&rig, id));
        assert_eq!([behind(ids[a]), behind(ids[b]), behind(ids[c])], [false, true, true], "the first window is the front tab of their group");

        // Files' windows E and F on workspace 1 with D, F in front there,
        // and the keyboard on workspace 0.
        let mut files = Program::connect(&mut rig, "olo.test.files", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.files".into());
        let (e, f) = (files.surface(), files.surface());
        let (e_id, f_id) = (files.make(&mut rig, e), files.make(&mut rig, f));
        rig.request_ok(Request::MoveToWorkspace { id: e_id, index: 1, output: None });
        rig.request_ok(Request::MoveToWorkspace { id: f_id, index: 1, output: None });
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: Some(display.name()) });
        rig.request_ok(Request::Activate { id: f_id });
        assert_eq!(front(&rig), vec![f_id, e_id, ids[d]], "F in front of E on workspace 1 before the act");
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: Some(display.name()) });
        rig.request_ok(Request::Activate { id: o });
        files.entered(&mut rig);
        let act = files.group();
        files.add(&act, e, 0);
        files.add(&act, f, 1);
        act.done();
        files.sync(&mut rig);
        assert_eq!((rig.state.showing(&display), front(&rig), focused(&rig)), (1, vec![e_id, f_id, ids[d]], Some(e_id)));
        assert_eq!(files.entered(&mut rig), vec![e], "the window in front on the first window's workspace had the keyboard on the way");
    });
}

/// What the desktop keeps over other windows stays over a window raised
/// behind: windows kept on top over one that opened under the one of
/// them with the keyboard. One of the act kept on top goes over the
/// first, and the others stay in order under it. A later window that is
/// a back tab of another
/// group comes in front of its tabs, under the first. In Focus mode a
/// window that opened behind stays a tab behind the one Focus shows,
/// never given the keyboard.
#[test]
fn a_window_raised_behind_keeps_the_desktops_rules() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_raised_behind_keeps_the_desktops_rules", || {
        let mut rig = Rig::start();
        let mut keeper = Program::connect(&mut rig, "olo.test.keeper", false);
        let mut mail = Program::connect(&mut rig, "olo.test.mail", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());

        // Two windows kept on top, the front one with the keyboard.
        let (low, high) = (keeper.open(&mut rig), keeper.open(&mut rig));
        rig.request_ok(Request::SetOnTop { id: low, on: Some(true) });
        rig.request_ok(Request::SetOnTop { id: high, on: Some(true) });
        assert_eq!((front(&rig), focused(&rig)), (vec![high, low], Some(high)));
        let act = tracker.group();
        let (w, x) = (tracker.surface(), tracker.surface());
        tracker.add(&act, x, 1);
        let x_id = tracker.make(&mut rig, x);
        assert_eq!((front(&rig), focused(&rig)), (vec![high, low, x_id], Some(high)), "a window opened behind took the keyboard or came over a window kept on top");
        tracker.add(&act, w, 0);
        let w_id = tracker.make(&mut rig, w);
        act.done();
        tracker.sync(&mut rig);
        assert_eq!((front(&rig), focused(&rig)), (vec![high, low, w_id, x_id], Some(w_id)));
        rig.request_ok(Request::SetOnTop { id: low, on: Some(false) });
        rig.request_ok(Request::SetOnTop { id: high, on: Some(false) });

        // Tracker's window V kept on top: an act of W, V and X.
        let v = tracker.surface();
        let v_id = tracker.make(&mut rig, v);
        rig.request_ok(Request::SetOnTop { id: v_id, on: Some(true) });
        let act = tracker.group();
        tracker.add(&act, w, 0);
        tracker.add(&act, v, 1);
        tracker.add(&act, x, 2);
        act.done();
        tracker.sync(&mut rig);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![v_id, w_id, x_id], Some(w_id)), "the window kept on top came between the others of the act");
        rig.request_ok(Request::SetOnTop { id: v_id, on: Some(false) });

        // Tracker's window Y, a back tab in Mail's group.
        let (m1, m2) = (mail.open(&mut rig), mail.open(&mut rig));
        let y = tracker.surface();
        let y_id = tracker.make(&mut rig, y);
        tick(&mut rig);
        rig.request_ok(Request::GroupWindow { id: y_id, with: m2, index: None });
        tick(&mut rig);
        rig.request_ok(Request::Activate { id: m2 });
        tick(&mut rig);
        let behind = |rig: &Rig, id: u64| rig.state.behind_in_group(&window(rig, id));
        assert!(behind(&rig, y_id) && !behind(&rig, m2), "Y is a back tab of Mail's group before the act");
        tracker.entered(&mut rig);
        let act = tracker.group();
        tracker.add(&act, w, 0);
        tracker.add(&act, y, 1);
        act.done();
        tracker.sync(&mut rig);
        tick(&mut rig);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![w_id, y_id], Some(w_id)));
        assert!(!behind(&rig, y_id) && behind(&rig, m2) && behind(&rig, m1), "Y came in front of Mail's tabs");
        assert_eq!(tracker.entered(&mut rig), vec![w], "Y had the keyboard on the way");

        // Focus mode, where an app's windows are one group: the window
        // opened behind is a tab behind the first.
        let display = rig.state.display_of(&window(&rig, w_id)).unwrap();
        rig.ask(&Request::SetWindowingMode { mode: WindowingMode::Focus, workspace: None, output: Some(display.name()) });
        tick(&mut rig);
        tracker.entered(&mut rig);
        let act = tracker.group();
        let z = tracker.surface();
        tracker.add(&act, w, 0);
        tracker.add(&act, z, 1);
        let z_id = tracker.make(&mut rig, z);
        act.done();
        tracker.sync(&mut rig);
        tick(&mut rig);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![w_id, z_id], Some(w_id)));
        assert!(behind(&rig, z_id) && !behind(&rig, w_id), "Focus showed the window opened behind in front of the first");
        assert_eq!(tracker.entered(&mut rig), Vec::<usize>::new(), "Focus gave Z the keyboard on the way");
    });
}

/// A program sends `done` before its new windows have drawn, as Olo's
/// kit does, and where each goes is settled at its first content: the
/// act waits for that. A later window put back where it had the keyboard
/// and was the active window takes neither on the way.
#[test]
fn a_group_done_before_its_windows_drew_is_raised_once_they_are_placed() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_group_done_before_its_windows_drew_is_raised_once_they_are_placed", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());

        // An earlier connection of this program's had window "olo.test.tracker 1"
        // in front, with the keyboard, when it went.
        let mut before = Program::connect(&mut rig, "olo.test.tracker", false);
        before.surface();
        let one = before.surface();
        before.make(&mut rig, one);
        before.quit(&mut rig);
        let o = other.open(&mut rig);

        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (a, b) = (tracker.surface(), tracker.surface());
        tracker.add(&act, a, 0);
        tracker.add(&act, b, 1);
        let b_id = tracker.begin(&mut rig, b);
        let a_id = tracker.begin(&mut rig, a);
        act.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, b);
        assert_eq!(focused(&rig), Some(a_id), "the later window, put back where it had the keyboard, took it");
        assert_eq!((active(&rig, a_id), active(&rig, b_id)), (true, false), "the later window, put back where it was the active one, was made it");
        tracker.draw(&mut rig, a);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![a_id, b_id, o], Some(a_id)));
        assert_eq!(tracker.entered(&mut rig), vec![a], "the later window had the keyboard on the way");
    });
}

/// An act of new windows of an app given a workspace of its own, done
/// before they drew: each goes to that workspace at its first content,
/// and the display goes there with them, the first in front with the
/// keyboard and the other directly under it. The later window, left in
/// front on the workspace shown as the first goes, is never given the
/// keyboard.
#[test]
fn a_group_done_before_its_windows_drew_goes_to_its_apps_workspace() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_group_done_before_its_windows_drew_goes_to_its_apps_workspace", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        rig.state.settings.tiling.app_workspaces.push(AppWorkspace { app_id: "olo.test.tracker".into(), workspace: 1 });
        let o = other.open(&mut rig);
        let display = rig.state.display_of(&window(&rig, o)).unwrap();

        tracker.heard.hold = true;
        let act = tracker.group();
        let (c, d) = (tracker.surface(), tracker.surface());
        tracker.add(&act, c, 0);
        tracker.add(&act, d, 1);
        let c_id = tracker.begin(&mut rig, c);
        let d_id = tracker.begin(&mut rig, d);
        act.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, c);
        tracker.draw(&mut rig, d);
        assert_eq!((rig.state.showing(&display), front(&rig), focused(&rig)), (1, vec![c_id, d_id], Some(c_id)), "the act on its app's workspace, shown");
        assert!(!tracker.entered(&mut rig).contains(&d), "the later window had the keyboard on the way");
    });
}

/// An act leaves a stack of tabs working as it did. A window that opens
/// behind while the keyboard is on a stack's panel opens under that
/// window, not over it. Two windows of an act that come out of a stack
/// leave the first as the stack's own: Next Tab goes from the first to
/// the second.
#[test]
fn a_group_keeps_a_stack_of_tabs_as_it_was() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_group_keeps_a_stack_of_tabs_as_it_was", || {
        let mut rig = Rig::start();
        let mut mail = Program::connect(&mut rig, "olo.test.mail", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        let stack = |rig: &mut Rig, front: u64| {
            tick(rig);
            let front = window(rig, front);
            let tabs = rig.state.bundle_frame(&front).unwrap().candidates(None).unwrap();
            rig.state.bundle_tabs(&front, &tabs).unwrap();
            rig.state.focused_bundle().expect("the keyboard on the stack's panel").id()
        };

        // Mail's two windows in a stack, the keyboard on its panel.
        let (_, m2) = (mail.open(&mut rig), mail.open(&mut rig));
        let panel = stack(&mut rig, m2);
        tracker.entered(&mut rig);
        let act = tracker.group();
        let (w, n) = (tracker.surface(), tracker.surface());
        tracker.add(&act, n, 1);
        let n_id = tracker.make(&mut rig, n);
        assert_eq!(top(&rig, 2), vec![panel, n_id], "a window opened behind came over the stack with the keyboard");
        tracker.add(&act, w, 0);
        let w_id = tracker.make(&mut rig, w);
        act.done();
        tracker.sync(&mut rig);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![w_id, n_id, panel], Some(w_id)));
        assert_eq!(tracker.entered(&mut rig), vec![w], "the window opened behind had the keyboard on the way");

        // Files' three windows in a stack; an act of two of them.
        let mut files = Program::connect(&mut rig, "olo.test.files", true);
        let (x, a, b) = (files.surface(), files.surface(), files.surface());
        let _x_id = files.make(&mut rig, x);
        let a_id = files.make(&mut rig, a);
        let b_id = files.make(&mut rig, b);
        stack(&mut rig, b_id);
        let act = files.group();
        files.add(&act, a, 0);
        files.add(&act, b, 1);
        act.done();
        files.sync(&mut rig);
        tick(&mut rig);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![a_id, b_id], Some(a_id)));
        rig.state.run_shortcut(Shortcut::NextTab, None);
        assert_eq!(focused(&rig), Some(b_id), "Next Tab didn't go from the first window of the act to the second");
    });
}

/// A window of an act put away before it drew (minimized, here) is
/// placed when its content comes, wherever it is, and the act waits for
/// that: with Tracker given workspace 1, the act ends there, shown, the
/// first window in front with the keyboard, no longer minimized, and the
/// size of what it drew. So whether it was minimized before `done` or
/// after, or drew while away before it joined the group at all.
#[test]
fn an_act_waits_for_a_window_put_away_before_it_drew() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_act_waits_for_a_window_put_away_before_it_drew", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let o = other.open(&mut rig);
        let display = rig.state.display_of(&window(&rig, o)).unwrap();
        // (Each case's program kept till the end: one going would move
        // the keyboard in the next.)
        let mut programs = Vec::new();
        for (app_id, case) in [("olo.test.tracker", "minimized before done"), ("olo.test.files", "minimized after done"), ("olo.test.mail", "drew while away before it joined")] {
            rig.state.settings.tiling.ungrouped_apps.push(app_id.into());
            rig.state.settings.tiling.app_workspaces.push(AppWorkspace { app_id: app_id.into(), workspace: 1 });
            rig.request_ok(Request::SwitchWorkspace { index: 0, output: Some(display.name()) });
            rig.request_ok(Request::Activate { id: o });
            let mut app = Program::connect(&mut rig, app_id, true);
            app.heard.hold = true;
            let (a, b) = (app.surface(), app.surface());
            let a_id = if case == "drew while away before it joined" {
                let a_id = app.begin(&mut rig, a);
                rig.request_ok(Request::Minimize { id: a_id });
                app.draw(&mut rig, a);
                a_id
            } else {
                0
            };
            let act = app.group();
            app.add(&act, a, 0);
            app.add(&act, b, 1);
            let b_id = app.begin(&mut rig, b);
            let a_id = match case {
                "minimized before done" => {
                    let a_id = app.begin(&mut rig, a);
                    rig.request_ok(Request::Minimize { id: a_id });
                    act.done();
                    a_id
                }
                "minimized after done" => {
                    let a_id = app.begin(&mut rig, a);
                    act.done();
                    app.sync(&mut rig);
                    rig.request_ok(Request::Minimize { id: a_id });
                    a_id
                }
                _ => {
                    act.done();
                    a_id
                }
            };
            app.sync(&mut rig);
            app.entered(&mut rig);
            app.draw(&mut rig, b);
            if case != "drew while away before it joined" {
                assert!(window(&rig, a_id).meta().minimized.get(), "{case}: the act came up before its first window was placed");
                app.draw(&mut rig, a);
            }
            let raised = (rig.state.showing(&display), top(&rig, 2), focused(&rig), window(&rig, a_id).meta().minimized.get());
            assert_eq!(raised, (1, vec![a_id, b_id], Some(a_id), false), "{case}: the act not on its app's workspace, shown");
            assert_eq!(window(&rig, a_id).content_size(), (WIDTH / 2, HEIGHT / 2).into(), "{case}: the first window isn't the size of what it drew away");
            assert!(!app.entered(&mut rig).contains(&b), "{case}: the later window had the keyboard on the way");
            programs.push(app);
        }
    });
}

/// An act whose first place is gone before `done` (its surface destroyed
/// before it was made) has the next as its front, and that window too
/// is kept from the keyboard till the act is raised: the window with the
/// keyboard going doesn't hand it on.
#[test]
fn an_act_without_its_first_place_keeps_the_others_from_the_keyboard() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_act_without_its_first_place_keeps_the_others_from_the_keyboard", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        other.open(&mut rig);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (a, b, c) = (tracker.surface(), tracker.surface(), tracker.surface());
        tracker.add(&act, a, 0);
        tracker.add(&act, b, 1);
        tracker.add(&act, c, 2);
        tracker.heard.surfaces[a].destroy();
        let b_id = tracker.begin(&mut rig, b);
        let c_id = tracker.begin(&mut rig, c);
        tracker.draw(&mut rig, b);
        act.done();
        tracker.sync(&mut rig);
        tracker.entered(&mut rig);
        other.quit(&mut rig);
        assert!(!tracker.entered(&mut rig).contains(&b), "B had the keyboard before the act was raised");
        tracker.draw(&mut rig, c);
        assert_eq!((front(&rig), focused(&rig)), (vec![b_id, c_id], Some(b_id)));
        assert_eq!(tracker.entered(&mut rig), vec![b]);
    });
}

/// A sheet closing over a window of an act not raised yet doesn't give
/// that window the keyboard back: the window under it that can have it
/// does.
#[test]
fn a_sheet_closing_over_a_window_of_a_waiting_act_gives_it_no_keyboard() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_sheet_closing_over_a_window_of_a_waiting_act_gives_it_no_keyboard", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        let o = other.open(&mut rig);
        let b = tracker.surface();
        let b_id = tracker.make(&mut rig, b);
        let sheet = tracker.surface();
        tracker.begin_child(&mut rig, sheet, Some(b));
        let sheet_id = tracker.drawn(&mut rig, sheet);
        assert_eq!(focused(&rig), Some(sheet_id), "the sheet has the keyboard");
        tracker.heard.hold = true;
        let act = tracker.group();
        let a = tracker.surface();
        tracker.add(&act, a, 0);
        tracker.add(&act, b, 1);
        tracker.sync(&mut rig);
        tracker.entered(&mut rig);
        tracker.close(&mut rig, sheet);
        tick(&mut rig);
        assert!(!tracker.entered(&mut rig).contains(&b), "the sheet's window had the keyboard back before the act was raised");
        assert_eq!(focused(&rig), Some(o));
        let a_id = tracker.begin(&mut rig, a);
        act.done();
        tracker.draw(&mut rig, a);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![a_id, b_id], Some(a_id)));
    });
}

/// A program has at most 64 groups unfinished, done ones whose windows
/// haven't drawn too: one more does nothing (its window at place 1 opens
/// as it would without it), and once those acts are raised a new group
/// works again.
#[test]
fn a_program_has_at_most_64_groups_unfinished() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_program_has_at_most_64_groups_unfinished", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        tracker.heard.hold = true;
        let t = tracker.surface();
        let t_id = tracker.begin(&mut rig, t);
        for _ in 0..64 {
            let act = tracker.group();
            tracker.add(&act, t, 0);
            act.done();
        }
        let past = tracker.group();
        let x = tracker.surface();
        tracker.add(&past, x, 1);
        let x_id = tracker.begin(&mut rig, x);
        assert_eq!(focused(&rig), Some(x_id), "a group past the 64 unfinished held its window behind");
        tracker.draw(&mut rig, t);
        assert_eq!(focused(&rig), Some(t_id), "the acts done weren't raised once their window drew");
        let next = tracker.group();
        let y = tracker.surface();
        tracker.add(&next, y, 1);
        tracker.begin(&mut rig, y);
        assert_eq!(focused(&rig), Some(t_id), "the acts raised still counted: a new group did nothing");
    });
}

/// After a restart, a later window of an act put back where it was but
/// waiting for its display to come back keeps the act waiting, and takes
/// no keyboard: once its display is given up for another, it is placed
/// there and the act is raised.
#[test]
fn an_act_waits_for_a_window_waiting_for_its_display() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_act_waits_for_a_window_waiting_for_its_display", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        let mut before = Program::connect(&mut rig, "olo.test.tracker", false);
        before.surface();
        let one = before.surface();
        before.make(&mut rig, one);
        before.quit(&mut rig);
        // Its place kept on a display not back yet, as just after a
        // restart.
        let place = rig.state.layout.iter_mut().find(|p| p.title == "olo.test.tracker 1").expect("its place kept");
        place.screen = Some(("DP-9".into(), [0, 0, WIDTH, HEIGHT]));
        place.screen_key = None;
        rig.state.display_wait_until = Some(Instant::now() + Duration::from_secs(3600));
        other.open(&mut rig);

        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (a, b) = (tracker.surface(), tracker.surface());
        tracker.add(&act, a, 0);
        tracker.add(&act, b, 1);
        let b_id = tracker.begin(&mut rig, b);
        let a_id = tracker.begin(&mut rig, a);
        act.done();
        tracker.draw(&mut rig, b);
        tracker.draw(&mut rig, a);
        assert!(rig.state.waiting_for_display.iter().any(|w| w.id() == b_id), "B isn't waiting for its display");
        assert_eq!(focused(&rig), Some(a_id));
        rig.state.display_wait_until = Some(Instant::now());
        rig.state.displays_changed();
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![a_id, b_id], Some(a_id)), "the act not raised once B was placed");
        assert!(!tracker.entered(&mut rig).contains(&b), "B had the keyboard");
    });
}

/// Send to Back gives the keyboard to the front window that can have it:
/// not a later window of an act not raised yet, nor picture in picture.
#[test]
fn send_to_back_passes_over_a_window_of_a_waiting_act() {
    isolated("input_handler::touch_input_tests::raise_group_tests::send_to_back_passes_over_a_window_of_a_waiting_act", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.extend(["olo.test.tracker".into(), "olo.test.other".into()]);
        let w = other.open(&mut rig);
        let pip = other.open(&mut rig);
        window(&rig, pip).meta().pip.set(true);
        let o = other.open(&mut rig);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (a, b) = (tracker.surface(), tracker.surface());
        tracker.add(&act, a, 0);
        tracker.add(&act, b, 1);
        tracker.begin(&mut rig, b);
        tracker.entered(&mut rig);
        assert_eq!(focused(&rig), Some(o));
        rig.request_ok(Request::SendToBack { id: o });
        assert_eq!(focused(&rig), Some(w), "Send to Back gave the keyboard to a window that can't have it");
        assert!(!tracker.entered(&mut rig).contains(&b));
    });
}

/// A program's later request wins (the design ruling of 2026-12-19).
/// Once a later group is raised, an earlier one not raised yet raises
/// nothing, whether it waits for `done` or for its windows to draw: its
/// windows take no keyboard as they are made or draw, nor are made the
/// active window, one put back where it had the keyboard too, and the
/// workspace stays. So with a group asked for before but reaching
/// app_server after (a lower order), and a window it names past the last
/// place opens as it would without a group. A later group with nothing
/// to raise supersedes nothing, and an earlier group ready first is
/// raised first, even when both were done before either was ready. Each
/// case's record is printed for its designer.
#[test]
fn a_later_group_of_a_program_wins_over_an_earlier_one_not_raised() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_later_group_of_a_program_wins_over_an_earlier_one_not_raised", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        rig.state.settings.tiling.ungrouped_apps.extend(["olo.test.tracker".into(), "olo.test.files".into(), "olo.test.mail".into()]);
        let o = other.open(&mut rig);
        let display = rig.state.display_of(&window(&rig, o)).unwrap();

        // (a) Tracker's earlier connection had "olo.test.tracker 1" in
        // front with the keyboard when it went. A reveal [A, B, D]
        // waiting for done: A and B made, not drawn, and D not made yet.
        let mut before = Program::connect(&mut rig, "olo.test.tracker", false);
        before.surface();
        let one = before.surface();
        before.make(&mut rig, one);
        before.quit(&mut rig);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        tracker.heard.hold = true;
        let earlier = tracker.group();
        let (a, b, d) = (tracker.surface(), tracker.surface(), tracker.surface());
        tracker.add(&earlier, a, 0);
        tracker.add(&earlier, b, 1);
        tracker.add(&earlier, d, 2);
        let b_id = tracker.begin(&mut rig, b);
        let a_id = tracker.begin(&mut rig, a);
        // A later reveal [C], raised.
        let later = tracker.group();
        let c = tracker.surface();
        tracker.add(&later, c, 0);
        let c_id = tracker.begin(&mut rig, c);
        later.done();
        tracker.draw(&mut rig, c);
        assert_eq!(focused(&rig), Some(c_id));
        let showing = rig.state.showing(&display);
        tracker.entered(&mut rig);
        let d_id = tracker.begin(&mut rig, d);
        tracker.draw(&mut rig, b);
        tracker.draw(&mut rig, a);
        tracker.draw(&mut rig, d);
        earlier.done();
        tracker.sync(&mut rig);
        // A group asked for before the later one, reaching app_server
        // only now.
        let old = tracker.group_of_order(1);
        let e = tracker.surface();
        tracker.add(&old, e, 0);
        let e_id = tracker.begin(&mut rig, e);
        tracker.draw(&mut rig, e);
        old.done();
        tracker.sync(&mut rig);
        assert_eq!((front(&rig)[0], focused(&rig), rig.state.showing(&display)), (c_id, Some(c_id), showing), "an earlier reveal came over the later one");
        assert_eq!(tracker.entered(&mut rig), Vec::<usize>::new(), "a window of an earlier reveal had the keyboard");
        assert!([a_id, b_id, d_id, e_id].iter().all(|id| !active(&rig, *id)), "a window of an earlier reveal was made the active one");
        record(&mut rig, "(a) [A, B] waiting, [C] raised, then A draws");

        // (b) Files: a reveal [F, G] done, waiting for F; a later reveal
        // whose one window goes before it draws, nothing to raise. F
        // draws: [F, G] is raised.
        let mut files = Program::connect(&mut rig, "olo.test.files", true);
        files.heard.hold = true;
        let earlier = files.group();
        let (f, g) = (files.surface(), files.surface());
        files.add(&earlier, f, 0);
        files.add(&earlier, g, 1);
        let g_id = files.begin(&mut rig, g);
        let f_id = files.begin(&mut rig, f);
        earlier.done();
        let later = files.group();
        let h = files.surface();
        files.add(&later, h, 0);
        files.begin(&mut rig, h);
        files.close(&mut rig, h);
        later.done();
        files.draw(&mut rig, g);
        files.draw(&mut rig, f);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![f_id, g_id], Some(f_id)), "a later reveal with nothing to raise superseded the earlier");
        record(&mut rig, "(b) [A, B] waiting, [C] with nothing to raise, then A draws");

        // (c) Mail: reveals [M, N] and [P], both done before either is
        // ready, P made last (so it has the keyboard). [M, N] is ready
        // first and is raised, then [P], in front.
        let mut mail = Program::connect(&mut rig, "olo.test.mail", true);
        mail.heard.hold = true;
        let first = mail.group();
        let (m, n) = (mail.surface(), mail.surface());
        mail.add(&first, m, 0);
        mail.add(&first, n, 1);
        let n_id = mail.begin(&mut rig, n);
        let m_id = mail.begin(&mut rig, m);
        first.done();
        let second = mail.group();
        let p = mail.surface();
        mail.add(&second, p, 0);
        let p_id = mail.begin(&mut rig, p);
        second.done();
        mail.sync(&mut rig);
        assert_eq!(focused(&rig), Some(p_id), "P, made last, has the keyboard");
        mail.draw(&mut rig, n);
        mail.draw(&mut rig, m);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![m_id, n_id], Some(m_id)), "the earlier reveal, ready first, wasn't raised");
        mail.draw(&mut rig, p);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![p_id, m_id, n_id], Some(p_id)));
        record(&mut rig, "(c) [A, B] raised before [C] is ready");

        // (a) again, with [A, B] done before [C] is raised: Notes' act is
        // waiting for A to draw when C is raised, and stays superseded as
        // A and B draw.
        let mut notes = Program::connect(&mut rig, "olo.test.notes", true);
        notes.heard.hold = true;
        let earlier = notes.group();
        let (a, b) = (notes.surface(), notes.surface());
        notes.add(&earlier, a, 0);
        notes.add(&earlier, b, 1);
        let b_id = notes.begin(&mut rig, b);
        let a_id = notes.begin(&mut rig, a);
        earlier.done();
        let later = notes.group();
        let c = notes.surface();
        notes.add(&later, c, 0);
        let c_id = notes.begin(&mut rig, c);
        later.done();
        notes.draw(&mut rig, c);
        assert_eq!((front(&rig)[0], focused(&rig)), (c_id, Some(c_id)));
        notes.entered(&mut rig);
        notes.draw(&mut rig, b);
        notes.draw(&mut rig, a);
        assert_eq!((front(&rig)[0], focused(&rig)), (c_id, Some(c_id)), "an earlier reveal done before the later one was raised came over it");
        assert_eq!(notes.entered(&mut rig), Vec::<usize>::new(), "a window of the earlier reveal had the keyboard");
        assert!(!active(&rig, a_id) && !active(&rig, b_id), "a window of the earlier reveal was made the active one");

        // A window an earlier group names past its last place is left out
        // of it, superseded or not: it opens in front with the keyboard.
        let old = notes.group_of_order(1);
        let x = notes.surface();
        notes.add(&old, x, 256);
        let x_id = notes.begin(&mut rig, x);
        assert_eq!(focused(&rig), Some(x_id), "a window at place 256 of a superseded group opened behind");
    });
}

/// A window of an act put away before it drew, whose place is on another
/// display, is put away on that display, on the workspace its place
/// names and that display shows: the act comes up there, each display
/// still showing its workspace.
#[test]
fn a_window_put_away_before_it_drew_is_placed_on_the_display_of_its_place() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_put_away_before_it_drew_is_placed_on_the_display_of_its_place", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        let o = other.open(&mut rig);
        let first = rig.state.display_of(&window(&rig, o)).unwrap();
        let second = rig.state.space.outputs().find(|d| **d != first).unwrap().clone();
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: Some(second.name()) });
        // Tracker's window 1 last on the second display, on workspace 1.
        let mut before = Program::connect(&mut rig, "olo.test.tracker", false);
        before.surface();
        let one = before.surface();
        before.make(&mut rig, one);
        before.quit(&mut rig);
        let place = rig.state.layout.iter_mut().find(|p| p.title == "olo.test.tracker 1").expect("its place kept");
        place.screen = Some((second.name(), [WIDTH, 0, WIDTH, HEIGHT]));
        place.screen_key = None;
        (place.x, place.y, place.workspace) = (WIDTH + 40, 40, 1);
        rig.request_ok(Request::Activate { id: o });

        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (b, a) = (tracker.surface(), tracker.surface());
        tracker.add(&act, a, 0);
        tracker.add(&act, b, 1);
        let a_id = tracker.begin(&mut rig, a);
        tracker.begin(&mut rig, b);
        rig.request_ok(Request::Minimize { id: a_id });
        act.done();
        tracker.draw(&mut rig, b);
        tracker.draw(&mut rig, a);
        let shown = (rig.state.showing(&first), rig.state.showing(&second), rig.state.display_of(&window(&rig, a_id)).map(|d| d.name()), focused(&rig));
        assert_eq!(shown, (0, 1, Some(second.name()), Some(a_id)), "the act not on the display and workspace of its first window's place");
    });
}

/// A window of an act not raised yet, or of a group superseded, put back
/// where it was after a restart (at its depth then, not on its own)
/// stays behind the window with the keyboard as it draws: being put back
/// doesn't bring it to the front.
#[test]
fn a_quiet_window_put_back_where_it_was_stays_behind() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_quiet_window_put_back_where_it_was_stays_behind", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        rig.state.settings.tiling.ungrouped_apps.extend(["olo.test.tracker".into(), "olo.test.files".into()]);
        let o = other.open(&mut rig);
        // Each app's window 1 kept at depth 2, in front, by the app_server
        // before a restart (an id of its own, not this one's).
        for app_id in ["olo.test.tracker", "olo.test.files"] {
            let mut before = Program::connect(&mut rig, app_id, false);
            before.surface();
            let one = before.surface();
            before.make(&mut rig, one);
            before.quit(&mut rig);
            let place = rig.state.layout.iter_mut().find(|p| p.title == format!("{app_id} 1")).expect("its place kept");
            (place.depth, place.id) = (2, 0);
        }
        rig.request_ok(Request::Activate { id: o });

        // B of an act not raised yet draws before A.
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (a, b) = (tracker.surface(), tracker.surface());
        tracker.add(&act, a, 0);
        tracker.add(&act, b, 1);
        let b_id = tracker.begin(&mut rig, b);
        let a_id = tracker.begin(&mut rig, a);
        act.done();
        tracker.draw(&mut rig, b);
        assert_eq!((front(&rig)[0], focused(&rig)), (a_id, Some(a_id)), "B of an act not raised yet, put back where it was, came in front");
        tracker.draw(&mut rig, a);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![a_id, b_id], Some(a_id)));

        // B of a group superseded draws after C was raised.
        let mut files = Program::connect(&mut rig, "olo.test.files", true);
        files.heard.hold = true;
        let earlier = files.group();
        let (a, b) = (files.surface(), files.surface());
        files.add(&earlier, a, 0);
        files.add(&earlier, b, 1);
        files.begin(&mut rig, b);
        let later = files.group();
        let c = files.surface();
        files.add(&later, c, 0);
        let c_id = files.begin(&mut rig, c);
        later.done();
        files.draw(&mut rig, c);
        files.draw(&mut rig, b);
        assert_eq!((front(&rig)[0], focused(&rig)), (c_id, Some(c_id)), "B of a group superseded, put back where it was, came in front");
    });
}

/// The window that had the keyboard as an act's first window opened, now
/// a later window of the act, isn't given the keyboard back, nor made the
/// active window, as the first window is put back where it was: neither
/// after a restart (as windows come back) nor when its app came back on
/// its own (back to what had them). The act gives them.
#[test]
fn a_window_of_a_waiting_act_isnt_given_the_keyboard_back() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_of_a_waiting_act_isnt_given_the_keyboard_back", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        rig.state.settings.tiling.ungrouped_apps.extend(["olo.test.tracker".into(), "olo.test.files".into()]);
        other.open(&mut rig);
        // (After a restart first: B, put back in front just before, would
        // be the window coming back in the other case's.)
        let mut programs = Vec::new();
        for (app_id, case) in [("olo.test.files", "after a restart"), ("olo.test.tracker", "back on its own")] {
            // Window 0 kept, not in front (whatever had the keyboard as
            // the program's windows went one by one); window 2 kept in
            // front.
            let mut before = Program::connect(&mut rig, app_id, false);
            let (zero, _, two) = (before.surface(), before.surface(), before.surface());
            before.make(&mut rig, zero);
            before.make(&mut rig, two);
            before.quit(&mut rig);
            for place in rig.state.layout.iter_mut().filter(|p| p.app_id == app_id) {
                place.focused = place.title.ends_with(" 2");
                if case == "after a restart" && place.title.ends_with(" 0") {
                    place.id = 0;
                }
            }
            let mut app = Program::connect(&mut rig, app_id, true);
            let (a, _, b, c) = (app.surface(), app.surface(), app.surface(), app.surface());
            // B put back in front, with the keyboard.
            let b_id = app.make(&mut rig, b);
            assert_eq!(focused(&rig), Some(b_id), "{case}: B put back without the keyboard");
            app.heard.hold = true;
            app.entered(&mut rig);
            let act = app.group();
            app.add(&act, a, 0);
            app.add(&act, b, 1);
            app.add(&act, c, 2);
            // (A first: C, with no place of its own, would take any of its
            // program's.)
            let a_id = app.begin(&mut rig, a);
            app.begin(&mut rig, c);
            act.done();
            app.draw(&mut rig, a);
            assert_eq!((focused(&rig), active(&rig, a_id), active(&rig, b_id)), (Some(a_id), true, false), "{case}: B had the keyboard or was the active window as A was put back");
            assert!(!app.entered(&mut rig).contains(&b), "{case}: B had the keyboard back");
            app.draw(&mut rig, c);
            programs.push(app);
        }
    });
}
