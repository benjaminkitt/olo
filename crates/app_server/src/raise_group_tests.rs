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
use wayland_protocols::xdg::dialog::v1::client::{xdg_dialog_v1::XdgDialogV1, xdg_wm_dialog_v1::XdgWmDialogV1};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::toplevel_tag::v1::client::xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1;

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

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod style_wire {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-window-style-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../interface/protocols/olo-window-style-v1.xml");
}
use style_wire::olo_window_style_v1::OloWindowStyleV1;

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
    /// Modal dialogs: an alert, which may name no parent.
    dialogs: Option<XdgWmDialogV1>,
    tags: Option<XdgToplevelTagManagerV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    manager: Option<OloRaiseGroupManagerV1>,
    style: Option<OloWindowStyleV1>,
    synced: usize,
    /// Each surface made, by its number.
    surfaces: Vec<wl_surface::WlSurface>,
    /// The surfaces given the keyboard, by number, in turn.
    entered: Vec<usize>,
    /// The surfaces whose window was last told it is out of sight
    /// (xdg_toplevel's `suspended`), in which Olo's kit draws nothing.
    suspended: Vec<wl_surface::WlSurface>,
    /// Surfaces drawn at a size of their own, not half the panel's.
    sizes: Vec<(wl_surface::WlSurface, (i32, i32))>,
    /// Each window draws, from then on, at the size it was last asked
    /// (when it draws: at its configure, or when told if `hold`), as a
    /// program that follows its configures does.
    follow: bool,
    /// Each draw asks for a frame callback, as a program with more to
    /// draw does (one app_server's rig, drawing nothing, never answers).
    frames: bool,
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
                // (Six, as the kit binds it: told when it is out of sight.)
                "xdg_wm_base" => c.shell = Some(registry.bind(name, version.min(6), qh, ())),
                "zxdg_decoration_manager_v1" => c.decorations = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_dialog_v1" => c.dialogs = Some(registry.bind(name, 1, qh, ())),
                "xdg_toplevel_tag_manager_v1" => c.tags = Some(registry.bind(name, 1, qh, ())),
                "olo_window_style_v1" => c.style = Some(registry.bind(name, 1, qh, ())),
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

/// A frame callback's user data: its answer isn't a sync's.
struct FrameCallback;

impl Dispatch<wl_callback::WlCallback, FrameCallback> for Heard {
    fn event(_: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &FrameCallback, _: &Connection, _: &QueueHandle<Self>) {}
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
            if !c.hold && !c.suspended.contains(surface) {
                c.paint(surface, qh);
            }
        }
    }
}

impl Heard {
    fn paint(&self, surface: &wl_surface::WlSurface, qh: &QueueHandle<Self>) {
        self.paint_at(surface, qh, (0, 0));
    }

    /// Drawn with its buffer moved by `(x, y)` from where it was
    /// (`wl_surface.attach`'s offset).
    fn paint_at(&self, surface: &wl_surface::WlSurface, qh: &QueueHandle<Self>, (x, y): (i32, i32)) {
        let file = tempfile::tempfile().unwrap();
        let size = WIDTH * HEIGHT * 4;
        file.set_len(size as u64).unwrap();
        let pool = self.shm.as_ref().unwrap().create_pool(file.as_fd(), size, qh, ());
        let (w, h) = self.sizes.iter().find(|(s, _)| s == surface).map_or((WIDTH / 2, HEIGHT / 2), |(_, size)| *size);
        let buffer = pool.create_buffer(0, w, h, WIDTH * 4, wl_shm::Format::Xrgb8888, qh, ());
        surface.attach(Some(&buffer), x, y);
        if self.frames {
            surface.frame(qh, FrameCallback);
        }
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
impl Dispatch<xdg_toplevel::XdgToplevel, wl_surface::WlSurface> for Heard {
    fn event(c: &mut Self, _: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, surface: &wl_surface::WlSurface, _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Configure { width, height, states } = event {
            if c.follow && width > 0 && height > 0 {
                c.sizes.retain(|(s, _)| s != surface);
                c.sizes.push((surface.clone(), (width, height)));
            }
            let suspended = states.as_chunks::<4>().0.iter().any(|s| u32::from_ne_bytes(*s) == xdg_toplevel::State::Suspended as u32);
            c.suspended.retain(|s| s != surface);
            if suspended {
                c.suspended.push(surface.clone());
            }
        }
    }
}
delegate_noop!(Heard: ignore ZxdgDecorationManagerV1);
delegate_noop!(Heard: ignore ZxdgToplevelDecorationV1);
delegate_noop!(Heard: ignore XdgWmDialogV1);
delegate_noop!(Heard: ignore XdgDialogV1);
delegate_noop!(Heard: ignore XdgToplevelTagManagerV1);
delegate_noop!(Heard: ignore OloRaiseGroupManagerV1);
delegate_noop!(Heard: ignore OloRaiseGroupV1);
delegate_noop!(Heard: ignore OloWindowStyleV1);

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
    dialogs: HashMap<usize, XdgDialogV1>,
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
        Self::connect_with_globals(rig, app_id, state, offered, offered)
    }

    fn connect_with_globals(rig: &mut Rig, app_id: &'static str, state: ClientState, offered: bool, style: bool) -> Self {
        let (server, peer) = UnixStream::pair().unwrap();
        let client = rig.state.display_handle.insert_client(server, std::sync::Arc::new(state)).unwrap().id();
        let connection = Connection::from_socket(peer).unwrap();
        let queue = connection.new_event_queue();
        let _registry = connection.display().get_registry(&queue.handle(), ());
        let mut program = Program { app_id, client, connection, queue, heard: Heard { raises: offered, ..Heard::default() }, windows: HashMap::new(), dialogs: HashMap::new(), order: 0 };
        program.sync(rig);
        program.sync(rig);
        assert_eq!(program.heard.offered, offered, "{app_id} was offered the raise-group global, or not, as it should be");
        assert_eq!(program.heard.style.is_some(), style, "only a direct Olo or OTalk client can style its windows");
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
        self.begin_as(rig, n, parent, None)
    }

    /// As `begin_child`, an alert: a modal dialog, as the kit's alerts
    /// are, over `parent` or naming none.
    fn begin_alert(&mut self, rig: &mut Rig, n: usize, parent: Option<usize>) -> u64 {
        self.begin_as(rig, n, parent, Some(true))
    }

    /// A floating panel, as the portal opens for a FileChooser request
    /// that names no parent.
    fn begin_panel(&mut self, rig: &mut Rig, n: usize) -> u64 {
        self.begin_as(rig, n, None, Some(false))
    }

    fn begin_as(&mut self, rig: &mut Rig, n: usize, parent: Option<usize>, modal: Option<bool>) -> u64 {
        let qh = self.queue.handle();
        let surface = self.heard.surfaces[n].clone();
        let xdg = self.heard.shell.as_ref().unwrap().get_xdg_surface(&surface, &qh, surface.clone());
        let toplevel = xdg.get_toplevel(&qh, surface.clone());
        toplevel.set_app_id(self.app_id.into());
        toplevel.set_title(format!("{} {n}", self.app_id));
        if let Some(parent) = parent {
            toplevel.set_parent(Some(&self.windows[&parent].1));
        }
        if let Some(modal) = modal {
            let dialog = self.heard.dialogs.as_ref().expect("app_server offers xdg_wm_dialog_v1").get_xdg_dialog(&toplevel, &qh, ());
            if modal {
                dialog.set_modal();
            } else {
                self.heard.tags.as_ref().unwrap().set_toplevel_tag(&toplevel, "floating".into());
            }
            self.dialogs.insert(n, dialog);
        }
        let decoration = self.heard.decorations.as_ref().unwrap().get_toplevel_decoration(&toplevel, &qh, ());
        surface.commit();
        self.windows.insert(n, (xdg, toplevel, decoration));
        self.sync(rig);
        let id = rig.state.all_windows().iter().find(|w| w.wl_surface().is_some_and(|s| self.is(&s, n))).map(|w| w.id());
        id.expect("app_server made the window")
    }

    /// Window `n` closed by its program: its toplevel and surface
    /// destroyed, after what made it a dialog, in the kit's order.
    fn close(&mut self, rig: &mut Rig, n: usize) {
        let (xdg, toplevel, decoration) = self.windows.remove(&n).expect("an open window");
        if let Some(dialog) = self.dialogs.remove(&n) {
            dialog.destroy();
        }
        decoration.destroy();
        toplevel.destroy();
        xdg.destroy();
        self.heard.surfaces[n].destroy();
        self.sync(rig);
    }

    /// Window `n` unmapped by its program with a null buffer, its
    /// toplevel kept (xdg-shell): it shows nothing till it maps again.
    fn unmap(&mut self, rig: &mut Rig, n: usize) {
        self.heard.surfaces[n].attach(None, 0, 0);
        self.heard.surfaces[n].commit();
        self.sync(rig);
    }

    /// Held surface `n` drawn now, and its first content placed. Told
    /// it is out of sight, it would draw nothing, as Olo's kit doesn't.
    fn draw(&mut self, rig: &mut Rig, n: usize) {
        self.sync(rig);
        assert!(!self.heard.suspended.contains(&self.heard.surfaces[n]), "{} {n} drawn while told it is out of sight, where Olo's kit draws nothing", self.app_id);
        self.heard.paint(&self.heard.surfaces[n], &self.queue.handle());
        self.sync(rig);
    }

    /// Held surface `n` drawn now with its buffer moved by `offset`.
    fn draw_at(&mut self, rig: &mut Rig, n: usize, offset: (i32, i32)) {
        self.sync(rig);
        self.heard.paint_at(&self.heard.surfaces[n], &self.queue.handle(), offset);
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

    /// Window `n` names this program's window `parent` as its parent
    /// from now on, or none (`xdg_toplevel.set_parent`).
    fn reparent(&mut self, rig: &mut Rig, n: usize, parent: Option<usize>) {
        self.windows[&n].1.set_parent(parent.map(|p| &self.windows[&p].1));
        self.sync(rig);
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

#[test]
fn active_borders_follow_focus_and_stay_with_their_own_toplevel() {
    isolated("input_handler::touch_input_tests::raise_group_tests::active_borders_follow_focus_and_stay_with_their_own_toplevel", || {
        let mut rig = Rig::start();
        let host = ClientState::default();
        host.direct_program("otalk");
        let mut first = Program::connect_with_globals(&mut rig, "olo.otalk.rex", host, false, true);
        let mut second = Program::connect(&mut rig, "olo.test.second", true);
        let (one, two, other) = (first.open(&mut rig), first.open(&mut rig), second.open(&mut rig));
        let style = first.heard.style.clone().unwrap();
        let peer = second.heard.style.clone().unwrap();
        let palette = crate::theme::palette();
        let colors = |rig: &Rig, id| window(rig, id).decoration().frame_colors(&palette);
        style.set_active_border(&first.heard.surfaces[0], 0x245ab0);
        style.set_active_border(&first.heard.surfaces[1], 0xa04f27);
        first.sync(&mut rig);
        rig.request_ok(Request::Activate { id: other });
        assert_eq!(colors(&rig, one), palette.frame_unfocused);
        assert_eq!(colors(&rig, two), palette.frame_unfocused);
        assert_eq!(colors(&rig, other), palette.frame_focused);
        peer.set_active_border(&second.heard.surfaces[0], 0x207652);
        second.sync(&mut rig);
        assert_eq!(colors(&rig, other)[2], [0x20, 0x76, 0x52, 255]);

        rig.request_ok(Request::Activate { id: one });
        assert_eq!(colors(&rig, one)[2], [0x24, 0x5a, 0xb0, 255]);
        assert_eq!(colors(&rig, one)[0], palette.frame_focused[0]);
        assert_eq!(colors(&rig, other), palette.frame_unfocused);
        rig.request_ok(Request::Minimize { id: one });
        style.set_active_border(&first.heard.surfaces[0], 0x70208c);
        first.sync(&mut rig);
        rig.request_ok(Request::Activate { id: two });
        assert_eq!(colors(&rig, two)[2], [0xa0, 0x4f, 0x27, 255]);
        style.reset_active_border(&first.heard.surfaces[1]);
        first.sync(&mut rig);
        assert_eq!(colors(&rig, two), palette.frame_focused);
        rig.request_ok(Request::Activate { id: one });
        assert_eq!(colors(&rig, one)[2], [0x70, 0x20, 0x8c, 255]);
        assert_eq!(colors(&rig, two), palette.frame_unfocused);
    });
}

#[test]
fn dragging_the_document_keeps_its_alerts_tab_active() {
    isolated("input_handler::touch_input_tests::raise_group_tests::dragging_the_document_keeps_its_alerts_tab_active", || {
        use olo_protocol::SyntheticEvent as Input;
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.editor", false);
        let (document, alert) = (app.surface(), app.surface());
        let editor = app.make(&mut rig, document);
        app.heard.sizes.push((app.heard.surfaces[alert].clone(), (128, 72)));
        app.begin_alert(&mut rig, alert, Some(document));
        let question = app.drawn(&mut rig, alert);
        tick(&mut rig);
        let before = frame(&rig, editor);
        let tab = listed(&mut rig, editor).tab_frame.expect("a document tab");
        let (x, y) = (f64::from(tab.x + tab.width / 2), f64::from(tab.y + tab.height / 2));
        assert_eq!((focused(&rig), active(&rig, question), active(&rig, editor)), (Some(question), true, false));
        for event in [
            Input::Move { x, y },
            Input::Button { button: 0x110, pressed: true },
            Input::Move { x: x + 30.0, y: y + 10.0 },
            Input::Move { x: x + 60.0, y: y + 20.0 },
            Input::Button { button: 0x110, pressed: false },
        ] {
            assert!(rig.state.synthetic_input(event));
            app.sync(&mut rig);
        }
        tick(&mut rig);
        assert_ne!(frame(&rig, editor).loc, before.loc, "the drag must move the document");
        assert_eq!((top(&rig, 1), focused(&rig)), (vec![question], Some(question)));
        assert_eq!((active(&rig, question), active(&rig, editor)), (true, false), "the highlighted tab should match the window receiving keys");
    });
}

#[test]
fn the_active_tab_dims_while_the_palette_has_the_keyboard() {
    isolated("input_handler::touch_input_tests::raise_group_tests::the_active_tab_dims_while_the_palette_has_the_keyboard", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.edit", false);
        let editor = app.open(&mut rig);
        tick(&mut rig);
        assert_eq!((focused(&rig), active(&rig, editor)), (Some(editor), true));
        let mut palette = super::KeyboardLayer::open(&mut rig, crate::power::PALETTE_LAYER);
        palette.sync(&mut rig);
        tick(&mut rig);
        assert!(matches!(rig.state.seat.get_keyboard().unwrap().current_focus(), Some(crate::focus::KeyboardFocusTarget::LayerSurface(layer)) if layer.namespace() == crate::power::PALETTE_LAYER));
        let lit = active(&rig, editor);
        palette.layer.destroy();
        palette._surface.destroy();
        palette.sync(&mut rig);
        tick(&mut rig);
        assert_eq!((lit, focused(&rig), active(&rig, editor)), (false, Some(editor), true));
    });
}

#[test]
fn minimizing_an_unfocused_window_keeps_the_keyboard_below_an_on_top_window() {
    isolated("input_handler::touch_input_tests::raise_group_tests::minimizing_an_unfocused_window_keeps_the_keyboard_below_an_on_top_window", || {
        let mut rig = Rig::start();
        let mut keeper = Program::connect(&mut rig, "olo.test.keeper", false);
        let mut typing = Program::connect(&mut rig, "olo.test.typing", false);
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let (above, editor, background) = (keeper.open(&mut rig), typing.open(&mut rig), other.open(&mut rig));
        rig.request_ok(Request::SetOnTop { id: above, on: Some(true) });
        rig.request_ok(Request::Activate { id: editor });
        assert_eq!((front(&rig)[0], focused(&rig)), (above, Some(editor)));
        keeper.entered(&mut rig);

        rig.request_ok(Request::SendToBack { id: background });
        assert_eq!((focused(&rig), keeper.entered(&mut rig)), (Some(editor), vec![]), "lowering a background window interrupted typing");
        rig.request_ok(Request::Minimize { id: background });
        let after_background = (listed(&mut rig, background).minimized, focused(&rig), keeper.entered(&mut rig));
        rig.request_ok(Request::Minimize { id: editor });
        assert_eq!((listed(&mut rig, editor).minimized, focused(&rig)), (true, Some(above)));
        assert_eq!(after_background, (true, Some(editor), vec![]), "hiding the background window must not send the keyboard to the front window");
    });
}

#[test]
fn an_app_alert_stays_over_its_document_as_the_file_panel_closes() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_app_alert_stays_over_its_document_as_the_file_panel_closes", || {
        let mut rig = Rig::start();
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let document = editor.surface();
        let id = editor.make(&mut rig, document);
        let size = frame(&rig, id).size;
        rig.request_ok(Request::Place { id, frame: olo_protocol::Frame { x: 40, y: 41, width: size.w, height: size.h } });
        let mut places = Vec::new();
        for named in [true, false] {
            let panel = editor.surface();
            editor.begin_child(&mut rig, panel, Some(document));
            let file = editor.drawn(&mut rig, panel);
            assert_eq!(focused(&rig), Some(file));
            editor.close(&mut rig, panel);
            assert_eq!(focused(&rig), Some(id));
            // An app alert names the document if the client's keyboard
            // Enter has already arrived and names no parent otherwise.
            let alert = editor.surface();
            editor.heard.sizes.push((editor.heard.surfaces[alert].clone(), (168, 88)));
            editor.begin_alert(&mut rig, alert, named.then_some(document));
            let message = editor.drawn(&mut rig, alert);
            let bounds = frame(&rig, message);
            assert_eq!(rig.state.parent_window(&window(&rig, message)).is_some(), named);
            places.push((bounds.loc, crate::layout::over_parent(frame(&rig, id), bounds.size)));
            editor.close(&mut rig, alert);
        }
        let mut service = Program::connect(&mut rig, "olo.test.service", false);
        let alert = service.surface();
        service.heard.sizes.push((service.heard.surfaces[alert].clone(), (168, 88)));
        service.begin_alert(&mut rig, alert, None);
        let message = service.drawn(&mut rig, alert);
        let bounds = frame(&rig, message);
        assert_eq!(bounds.loc, ((WIDTH - bounds.size.w) / 2, (HEIGHT - bounds.size.h) / 2).into(), "an unrelated app used the document");
        assert!(places.iter().all(|(at, wanted)| at == wanted), "after and before keyboard Enter, actual and expected positions {places:?}");
    });
}

#[test]
fn a_late_dialog_stays_behind_the_window_that_took_the_keyboard() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_late_dialog_stays_behind_the_window_that_took_the_keyboard", || {
        let mut rig = Rig::start();
        let mut editor = Program::connect(&mut rig, "olo.test.editor", true);
        let mut service = Program::connect(&mut rig, "olo.test.service", true);
        let document = editor.surface();
        let owner = editor.make(&mut rig, document);
        editor.heard.hold = true;
        for named in [true, false] {
            let dialog = editor.surface();
            let late = editor.begin_alert(&mut rig, dialog, named.then_some(document));
            assert_eq!(focused(&rig), Some(late));
            let prompt = service.surface();
            service.begin_alert(&mut rig, prompt, None);
            let front = service.drawn(&mut rig, prompt);
            editor.entered(&mut rig);
            editor.draw(&mut rig, dialog);
            tick(&mut rig);
            assert_eq!((top(&rig, 3), focused(&rig)), (vec![front, late, owner], Some(front)));
            assert!(active(&rig, front) && !active(&rig, late));
            assert!(editor.entered(&mut rig).is_empty());

            rig.request_ok(Request::Activate { id: late });
            assert_eq!((top(&rig, 1), focused(&rig), active(&rig, late)), (vec![late], Some(late), true));
            assert_eq!(editor.entered(&mut rig), [dialog], "the activated dialog must receive the keyboard before it closes");
            service.close(&mut rig, prompt);
            editor.close(&mut rig, dialog);
        }
    });
}

#[test]
fn activating_a_parent_and_closing_a_sibling_keep_typing_in_the_front_alert() {
    isolated("input_handler::touch_input_tests::raise_group_tests::activating_a_parent_and_closing_a_sibling_keep_typing_in_the_front_alert", || {
        let mut rig = Rig::start();
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let (parent, panel, first, second) = (editor.surface(), editor.surface(), editor.surface(), editor.surface());
        let id = editor.make(&mut rig, parent);
        editor.begin_child(&mut rig, panel, Some(parent));
        editor.drawn(&mut rig, panel);
        rig.request_ok(Request::Activate { id });
        assert_eq!(focused(&rig), Some(id), "a Find panel should let its owner take the keyboard");
        editor.begin_alert(&mut rig, first, Some(parent));
        let a = editor.drawn(&mut rig, first);
        editor.begin_alert(&mut rig, second, Some(parent));
        let b = editor.drawn(&mut rig, second);
        editor.entered(&mut rig);
        rig.request_ok(Request::Activate { id });
        let activated = focused(&rig);
        editor.close(&mut rig, second);
        tick(&mut rig);
        assert_eq!((activated, focused(&rig)), (Some(b), Some(a)));
        assert!(!editor.entered(&mut rig).contains(&parent), "the document received keys through its alert");
    });
}

#[test]
fn minimizing_a_parent_leaves_the_keyboard_with_its_mapped_modal() {
    isolated("input_handler::touch_input_tests::raise_group_tests::minimizing_a_parent_leaves_the_keyboard_with_its_mapped_modal", || {
        let mut rig = Rig::start();
        let mut keeper = Program::connect(&mut rig, "olo.test.keeper", false);
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let above = keeper.open(&mut rig);
        let (parent, alert) = (editor.surface(), editor.surface());
        let parent_id = editor.make(&mut rig, parent);
        editor.begin_alert(&mut rig, alert, Some(parent));
        let alert_id = editor.drawn(&mut rig, alert);
        rig.request_ok(Request::SetOnTop { id: above, on: Some(true) });
        assert_eq!((front(&rig)[0], focused(&rig)), (above, Some(alert_id)));

        rig.request_ok(Request::Minimize { id: parent_id });
        assert!(listed(&mut rig, parent_id).minimized);
        assert!(front(&rig).contains(&alert_id), "the modal still shows");
        let after_parent = focused(&rig);
        rig.request_ok(Request::Minimize { id: alert_id });
        assert_eq!(focused(&rig), Some(above));
        assert_eq!(after_parent, Some(alert_id), "only hiding the modal gives up its keyboard focus");
    });
}

#[test]
fn showing_the_desktop_never_gives_the_keyboard_to_a_window_behind_another() {
    isolated("input_handler::touch_input_tests::raise_group_tests::showing_the_desktop_never_gives_the_keyboard_to_a_window_behind_another", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.editor".into());
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let (behind, typing) = (editor.open(&mut rig), editor.open(&mut rig));
        assert_eq!((front(&rig), focused(&rig)), (vec![typing, behind], Some(typing)));
        editor.entered(&mut rig);
        let toggle = || Request::RunShortcut { id: "show-desktop".into(), window: None, output: None };
        rig.request_ok(toggle());
        assert_eq!((front(&rig), focused(&rig)), (vec![], None));
        let hiding = editor.entered(&mut rig);
        rig.request_ok(toggle());
        assert_eq!((front(&rig), focused(&rig)), (vec![typing, behind], Some(typing)));
        assert_eq!((hiding, editor.entered(&mut rig)), (vec![], vec![1]), "only the second window should get the keyboard back");
    });
}

#[test]
fn showing_the_desktop_keeps_a_separate_stack_for_each_workspace() {
    isolated("input_handler::touch_input_tests::raise_group_tests::showing_the_desktop_keeps_a_separate_stack_for_each_workspace", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.editor".into());
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let (behind, typing, away, moved) = (editor.open(&mut rig), editor.open(&mut rig), editor.open(&mut rig), editor.open(&mut rig));
        rig.request_ok(Request::MoveToWorkspace { id: away, index: 1, output: None });
        let toggle = || Request::RunShortcut { id: "show-desktop".into(), window: None, output: None };
        rig.request_ok(toggle());
        rig.request_ok(Request::MoveToWorkspace { id: moved, index: 1, output: None });
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: None });
        assert_eq!(front(&rig), vec![away]);
        rig.request_ok(toggle());
        assert_eq!((rig.state.workspace(), front(&rig), focused(&rig)), (1, vec![], None));
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: None });
        rig.request_ok(toggle());
        assert_eq!((front(&rig), focused(&rig)), (vec![typing, behind], Some(typing)));
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: None });
        assert!(front(&rig).is_empty());
        rig.request_ok(toggle());
        assert_eq!((front(&rig), focused(&rig)), (vec![away], Some(away)));
        assert!(listed(&mut rig, moved).minimized);
    });
}

#[test]
fn showing_the_desktop_restores_the_order_after_a_canceled_preview() {
    isolated("input_handler::touch_input_tests::raise_group_tests::showing_the_desktop_restores_the_order_after_a_canceled_preview", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let (behind, typing) = (other.open(&mut rig), editor.open(&mut rig));
        let toggle = || Request::RunShortcut { id: "show-desktop".into(), window: None, output: None };
        rig.request_ok(toggle());
        // Preview the lower window last, so it goes back at the end of
        // the parked list. Escape must leave the original stack intact.
        rig.state.twitch_step(true, false, false);
        if focused(&rig) != Some(behind) {
            rig.state.twitch_step(true, false, false);
        }
        assert_eq!(focused(&rig), Some(behind));
        rig.state.twitch_cancel();
        assert!(front(&rig).is_empty());
        rig.request_ok(toggle());
        assert_eq!((front(&rig), focused(&rig)), (vec![typing, behind], Some(typing)));
    });
}

#[test]
fn showing_the_desktop_does_not_hide_or_focus_the_other_display() {
    isolated("input_handler::touch_input_tests::raise_group_tests::showing_the_desktop_does_not_hide_or_focus_the_other_display", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.editor".into());
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let (other, typing) = (editor.open(&mut rig), editor.open(&mut rig));
        rig.request_ok(Request::MoveToWorkspace { id: other, index: 0, output: Some("DSI-2".into()) });
        rig.request_ok(Request::Activate { id: typing });
        assert_eq!(listed(&mut rig, typing).output.as_deref(), Some("DSI-1"));
        editor.entered(&mut rig);
        let toggle = || Request::RunShortcut { id: "show-desktop".into(), window: None, output: None };
        rig.request_ok(toggle());
        assert_eq!((front(&rig), focused(&rig)), (vec![other], None));
        rig.request_ok(toggle());
        assert_eq!((front(&rig), focused(&rig)), (vec![typing, other], Some(typing)));
        assert_eq!(editor.entered(&mut rig), vec![1]);
    });
}

#[test]
fn showing_the_desktop_skips_a_hidden_dialog_moved_with_its_document() {
    isolated("input_handler::touch_input_tests::raise_group_tests::showing_the_desktop_skips_a_hidden_dialog_moved_with_its_document", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.editor".into());
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let other = editor.open(&mut rig);
        let (document, panel) = (editor.surface(), editor.surface());
        let owner = editor.make(&mut rig, document);
        editor.begin_child(&mut rig, panel, Some(document));
        let dialog = editor.drawn(&mut rig, panel);
        let move_over = |id| Request::MoveToWorkspace { id, index: 0, output: Some("DSI-2".into()) };
        let toggle = || Request::RunShortcut { id: "show-desktop".into(), window: None, output: None };
        rig.request_ok(move_over(other));
        rig.request_ok(Request::Activate { id: dialog });
        rig.request_ok(toggle());
        assert!(listed(&mut rig, owner).minimized && listed(&mut rig, dialog).minimized);
        rig.request_ok(move_over(owner));
        assert_eq!(listed(&mut rig, dialog).output.as_deref(), Some("DSI-2"));
        rig.request_ok(Request::Activate { id: other });
        rig.request_ok(toggle());
        assert!(front(&rig).is_empty(), "the second display restored a dialog hidden on the first");
        rig.request_ok(toggle());
        assert_eq!((front(&rig), focused(&rig)), (vec![other], Some(other)));
    });
}

#[test]
fn showing_the_desktop_leaves_manually_minimized_windows_alone() {
    isolated("input_handler::touch_input_tests::raise_group_tests::showing_the_desktop_leaves_manually_minimized_windows_alone", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.editor".into());
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let (old, kept, manual, closing) = (editor.open(&mut rig), editor.open(&mut rig), editor.open(&mut rig), editor.open(&mut rig));
        rig.request_ok(Request::Minimize { id: old });
        let toggle = || Request::RunShortcut { id: "show-desktop".into(), window: None, output: None };
        rig.request_ok(toggle());
        assert!(listed(&mut rig, closing).minimized);
        editor.close(&mut rig, 3);
        rig.request_ok(Request::Activate { id: manual });
        rig.request_ok(Request::Minimize { id: manual });
        rig.request_ok(toggle());
        assert_eq!((front(&rig), focused(&rig)), (vec![kept], Some(kept)));
        assert!(listed(&mut rig, old).minimized && listed(&mut rig, manual).minimized);
    });
}

#[test]
fn hiding_an_app_does_not_give_the_keyboard_to_another_window_it_is_hiding() {
    isolated("input_handler::touch_input_tests::raise_group_tests::hiding_an_app_does_not_give_the_keyboard_to_another_window_it_is_hiding", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.editor".into());
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let survivor = other.open(&mut rig);
        let (above, typing) = (editor.open(&mut rig), editor.open(&mut rig));
        rig.request_ok(Request::SetOnTop { id: above, on: Some(true) });
        rig.request_ok(Request::Activate { id: typing });
        assert_eq!((front(&rig), focused(&rig)), (vec![above, typing, survivor], Some(typing)));
        editor.entered(&mut rig);

        rig.request_ok(Request::RunShortcut { id: "hide-app".into(), window: Some(typing), output: None });
        assert_eq!((front(&rig), focused(&rig)), (vec![survivor], Some(survivor)));
        assert!(listed(&mut rig, above).minimized && listed(&mut rig, typing).minimized);
        assert!(editor.entered(&mut rig).is_empty(), "Hide App sent keys through another window about to be hidden");
    });
}

#[test]
fn a_running_otalk_window_survives_reload_even_without_a_launcher() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_running_otalk_window_survives_reload_even_without_a_launcher", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.otalk.239be9f3c41865bf6aaf15e0", false);
        let mut other = Program::connect(&mut rig, "org.example.otalk", false);
        let first = app.open(&mut rig);
        let second = other.open(&mut rig);
        assert!(!listed(&mut rig, second).kept);
        assert!(listed(&mut rig, first).kept);
    });
}

#[test]
fn a_press_while_a_reveal_waits_wins_but_closing_a_menu_allows_the_reveal() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_press_while_a_reveal_waits_wins_but_closing_a_menu_allows_the_reveal", || {
        use super::super::{InputTime, SYNTHETIC_DEVICE, wl_pointer::ButtonState};
        let mut rig = Rig::start();
        let mut editor = super::Window::framed(&mut rig, 0);
        let typing = focused(&rig).unwrap();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let first = tracker.open(&mut rig);
        tracker.heard.hold = true;
        for before_done in [true, false] {
            rig.request_ok(Request::Activate { id: first });
            let act = tracker.group();
            let n = tracker.surface();
            tracker.add(&act, n, 0);
            tracker.add(&act, 0, 1);
            let new = tracker.begin(&mut rig, n);
            if !before_done {
                act.done();
                tracker.sync(&mut rig);
            }
            tracker.entered(&mut rig);
            rig.state.warp_pointer(((WIDTH - 26) as f64, (HEIGHT - 45) as f64).into());
            for phase in [ButtonState::Pressed, ButtonState::Released] {
                rig.state.pointer_button(SYNTHETIC_DEVICE, 0x110, phase, InputTime::now());
            }
            assert_eq!(focused(&rig), Some(typing), "the press reached the editor");
            if before_done {
                act.done();
            }
            tracker.draw(&mut rig, n);
            tick(&mut rig);
            assert_eq!((focused(&rig), top(&rig, 1), tracker.entered(&mut rig)), (Some(typing), vec![typing], vec![]), "reveal of {new} interrupted typing");
        }
        let menu = editor.open_menu(&mut rig);
        let act = tracker.group();
        tracker.add(&act, 0, 0);
        tracker.sync(&mut rig);
        editor.close_menu(&mut rig, menu);
        rig.step();
        act.done();
        tracker.sync(&mut rig);
        assert_eq!(focused(&rig), Some(first), "dismissing the menu cancelled the reveal it started");
    });
}

#[test]
fn a_new_olo_program_opening_after_a_switch_keeps_the_users_choice() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_new_olo_program_opening_after_a_switch_keeps_the_users_choice", || {
        let mut rig = Rig::start();
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let typing = editor.open(&mut rig);
        rig.state.run_shortcut(Shortcut::NextWorkspace, None);
        let mut late = Program::connect(&mut rig, "olo.test.late", true);
        rig.state.run_shortcut(Shortcut::PreviousWorkspace, None);
        assert_eq!(focused(&rig), Some(typing));
        late.open(&mut rig);
        tick(&mut rig);
        assert_eq!((focused(&rig), top(&rig, 1), late.entered(&mut rig)), (Some(typing), vec![typing], vec![]));
        let new = late.open(&mut rig);
        assert_eq!(focused(&rig), Some(new), "the interruption should not affect later requests");
    });
}

#[test]
fn the_first_folder_opened_from_the_desktop_gets_the_keyboard_after_a_workspace_choice() {
    isolated("input_handler::touch_input_tests::raise_group_tests::the_first_folder_opened_from_the_desktop_gets_the_keyboard_after_a_workspace_choice", || {
        use super::{
            Client, Window,
            zwlr_layer_shell_v1::Layer,
            zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity},
        };
        use olo_protocol::SyntheticEvent as Input;

        let mut rig = Rig::start();
        let (server, peer) = UnixStream::pair().unwrap();
        rig.state.display_handle.insert_client(server, std::sync::Arc::new(ClientState { ours: true.into(), ..ClientState::default() })).unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let _registry = connection.display().get_registry(&qh, ());
        let mut sync = |rig: &mut Rig, client: &mut Client| Window::roundtrip(rig, &connection, &mut queue, client);
        sync(&mut rig, &mut client);
        client.keyboard = Some(client.seat.as_ref().unwrap().get_keyboard(&qh, ()));
        let desktop = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let layer = client.layers.as_ref().unwrap().get_layer_surface(&desktop, None, Layer::Background, "desktop".into(), &qh, desktop.clone());
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
        desktop.commit();
        sync(&mut rig, &mut client);
        sync(&mut rig, &mut client);

        let mut late = Program::connect(&mut rig, "olo.test.late", true);
        rig.state.run_shortcut(Shortcut::Workspace(0), None);
        for event in [Input::Move { x: 24.0, y: 80.0 }, Input::Button { button: 0x110, pressed: true }, Input::Button { button: 0x110, pressed: false }] {
            assert!(rig.state.synthetic_input(event));
        }
        late.open(&mut rig);
        sync(&mut rig, &mut client);
        assert_eq!(client.command_focus.as_ref(), Some(&desktop), "another program took the desktop's keyboard");

        let home = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = client.shell.as_ref().unwrap().get_xdg_surface(&home, &qh, home.clone());
        let folder = xdg.get_toplevel(&qh, ());
        folder.set_app_id("olo.test.tracker".into());
        home.commit();
        sync(&mut rig, &mut client);
        sync(&mut rig, &mut client);
        assert_eq!(client.command_focus.as_ref(), Some(&home));
    });
}

#[test]
fn the_group_is_ready_on_the_first_frame_back_on_its_workspace() {
    isolated("input_handler::touch_input_tests::raise_group_tests::the_group_is_ready_on_the_first_frame_back_on_its_workspace", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.folders", true);
        let (a, b) = (app.open(&mut rig), app.open(&mut rig));
        tick(&mut rig);
        assert!(listed(&mut rig, a).group.is_some());
        let act = app.group();
        app.add(&act, 0, 0);
        app.sync(&mut rig);
        rig.state.run_shortcut(Shortcut::NextWorkspace, None);
        tick(&mut rig);
        act.done();
        app.sync(&mut rig);
        let stayed = rig.state.workspace();
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: None });
        let groups = (listed(&mut rig, a).group, listed(&mut rig, b).group);
        assert_eq!((stayed, groups.0.is_some(), groups.0 == groups.1), (1, true, true));
        assert_eq!(focused(&rig), Some(b));
    });
}

#[test]
fn an_editor_moved_to_another_workspace_joins_the_tabs_at_their_tile() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_editor_moved_to_another_workspace_joins_the_tabs_at_their_tile", || {
        use olo_protocol::Tile;
        // The shortcut follows the window at once. Deskbar can leave it
        // parked until the user switches to the destination workspace.
        for (source, residents, follow) in [(1, 1, true), (2, 1, true), (3, 2, true), (1, 1, false), (2, 1, false)] {
            let mut rig = Rig::start();
            let mut app = Program::connect(&mut rig, "olo.test.editor", false);
            app.heard.follow = true;
            for _ in 0..source + residents {
                app.open(&mut rig);
                tick(&mut rig);
            }
            let mut press = |rig: &mut Rig, shortcut| {
                rig.state.run_shortcut(shortcut, None);
                for id in front(rig) {
                    let w = window(rig, id);
                    rig.state.glide_finish(&w);
                }
                // Resume tabs on the new workspace before the client
                // receives its configure and commits at the new size.
                tick(rig);
                app.sync(rig);
                app.sync(rig);
                tick(rig);
            };
            press(&mut rig, Shortcut::Tile(Tile::Left));
            for i in 0..residents {
                if i > 0 {
                    press(&mut rig, Shortcut::Workspace(0));
                }
                press(&mut rig, Shortcut::WindowToWorkspace(1));
            }
            press(&mut rig, Shortcut::Tile(if residents == 1 { Tile::Right } else { Tile::Bottom }));
            let resident = focused(&rig).unwrap();
            let destination = listed(&mut rig, resident);
            assert!(destination.part.is_some());
            assert_eq!(front(&rig).len(), residents);

            press(&mut rig, Shortcut::Workspace(0));
            let moving = focused(&rig).unwrap();
            assert_eq!(front(&rig).len(), source);
            let original = listed(&mut rig, moving);
            assert_ne!(original.part, destination.part);
            if follow {
                press(&mut rig, Shortcut::WindowToWorkspace(1));
            } else {
                rig.request_ok(Request::MoveToWorkspace { id: moving, index: 1, output: None });
                tick(&mut rig);
                press(&mut rig, Shortcut::Workspace(1));
            }
            let joined = listed(&mut rig, moving);
            assert_eq!((joined.workspace, focused(&rig), tabs(&rig, moving).len()), (1, Some(moving), residents + 1));
            let check = |rig: &mut Rig, step| {
                let now = listed(rig, resident);
                assert_eq!((now.frame, now.part), (destination.frame, destination.part), "{source} to {residents}, follow={follow}, {step}");
            };
            check(&mut rig, "join");
            assert_eq!((joined.frame, joined.part), (destination.frame, destination.part));
            press(&mut rig, Shortcut::UndoArrangement);
            assert_eq!(listed(&mut rig, moving).workspace, 0);
            check(&mut rig, "undo");
            press(&mut rig, Shortcut::Workspace(0));
            let back = listed(&mut rig, moving);
            assert_eq!((back.frame, back.part), (original.frame, original.part));
            press(&mut rig, Shortcut::Workspace(1));
            press(&mut rig, Shortcut::RedoArrangement);
            check(&mut rig, "redo");
            assert_eq!(listed(&mut rig, moving).part, destination.part);
        }
    });
}

#[test]
fn a_new_or_restored_tab_takes_the_group_frame_before_its_first_paint() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_new_or_restored_tab_takes_the_group_frame_before_its_first_paint", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.folders", false);
        let a = app.open(&mut rig);
        let old = frame(&rig, a);
        let place = |rig: &mut Rig, x| {
            let frame = olo_protocol::Frame { x, y: 84, width: old.size.w, height: old.size.h };
            rig.request_ok(Request::Place { id: a, frame });
        };
        place(&mut rig, 105);
        let b = app.open(&mut rig);
        assert_eq!(frame(&rig, a).loc, (105, 84).into(), "the second tab moved the first window");
        let joined = |rig: &mut Rig| {
            let group = listed(rig, a).group;
            (group.is_some() && listed(rig, b).group == group, frame(rig, b) == frame(rig, a))
        };
        let first = joined(&mut rig);
        tick(&mut rig);
        rig.request_ok(Request::Minimize { id: b });
        tick(&mut rig);
        place(&mut rig, 25);
        rig.request_ok(Request::ActivateAll { ids: vec![b] });
        assert_eq!((first, joined(&mut rig)), ((true, true), (true, true)));
    });
}

#[test]
fn a_tab_restored_behind_the_front_never_keeps_the_keyboard() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_tab_restored_behind_the_front_never_keeps_the_keyboard", || {
        let mut rig = Rig::start();
        let mut before = Program::connect(&mut rig, "olo.test.folders", false);
        let ids = [before.open(&mut rig), before.open(&mut rig)];
        tick(&mut rig);
        let mut places = Vec::new();
        for (i, id) in ids.into_iter().enumerate() {
            let mut p = rig.state.placement_of(&window(&rig, id), None).unwrap();
            p.client = None;
            p.id = 0;
            p.depth = i as u32 + 1;
            p.focused = false;
            places.push(p);
        }
        before.quit(&mut rig);
        rig.state.layout = places;
        let mut after = Program::connect(&mut rig, "olo.test.folders", false);
        let (back, front) = (after.surface(), after.surface());
        let front = after.make(&mut rig, front);
        tick(&mut rig);
        let back = after.make(&mut rig, back);
        tick(&mut rig);
        assert_eq!(top(&rig, 2), vec![front, back]);
        assert!(window(&rig, back).tab_only());
        assert_eq!(focused(&rig), Some(front));
    });
}

#[test]
fn deskbar_gives_the_keyboard_directly_to_the_app_on_another_workspace() {
    isolated("input_handler::touch_input_tests::raise_group_tests::deskbar_gives_the_keyboard_directly_to_the_app_on_another_workspace", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let other_id = other.open(&mut rig);
        let id = editor.open(&mut rig);
        rig.request_ok(Request::Minimize { id });
        assert_eq!(focused(&rig), Some(other_id));
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: None });
        assert_eq!(focused(&rig), None);
        other.entered(&mut rig);
        rig.request_ok(Request::ActivateAll { ids: vec![id] });
        assert_eq!((focused(&rig), other.entered(&mut rig)), (Some(id), vec![]));
    });
}

#[test]
fn placing_a_background_tab_moves_the_group_and_keeps_the_active_page() {
    isolated("input_handler::touch_input_tests::raise_group_tests::placing_a_background_tab_moves_the_group_and_keeps_the_active_page", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.editor", false);
        app.heard.follow = true;
        let a = app.open(&mut rig);
        tick(&mut rig);
        let b = app.open(&mut rig);
        tick(&mut rig);
        assert_eq!(tabs(&rig, b), vec![a, b]);
        assert_eq!(focused(&rig), Some(b));
        let f = frame(&rig, b);
        let to = olo_protocol::Frame { x: 63, y: 84, width: f.size.w, height: f.size.h };
        rig.request_ok(Request::Place { id: a, frame: to });
        tick(&mut rig);
        assert_eq!(frame(&rig, b).loc, (to.x, to.y).into());
        assert_eq!(frame(&rig, a), frame(&rig, b));
        assert_eq!((top(&rig, 2), focused(&rig), active(&rig, b)), (vec![b, a], Some(b), true));
        assert!(window(&rig, a).tab_only() && !window(&rig, b).tab_only());
    });
}

#[test]
fn a_move_before_the_first_buffer_keeps_the_apps_size() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_move_before_the_first_buffer_keeps_the_apps_size", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.editor", false);
        app.heard.hold = true;
        app.heard.follow = true;
        let n = app.surface();
        let id = app.begin(&mut rig, n);
        let before = listed(&mut rig, id);
        assert_eq!(before.output.as_deref(), Some("DSI-1"));
        rig.request_ok(Request::MoveToWorkspace { id, index: 0, output: Some("DSI-2".into()) });
        app.draw(&mut rig, n);
        let moved = listed(&mut rig, id);
        assert_eq!(moved.output.as_deref(), Some("DSI-2"));
        let content = moved.content.unwrap();
        assert_eq!((content.width, content.height), (WIDTH / 2, HEIGHT / 2));
        rig.request_ok(Request::Minimize { id });
        rig.request_ok(Request::Activate { id });
        assert_eq!(listed(&mut rig, id).frame, moved.frame);
    });
}

/// What `list_windows` says of window `id`.
fn listed(rig: &mut Rig, id: u64) -> olo_protocol::WindowInfo {
    let (Reply::Windows { windows }, _) = rig.ask(&Request::ListWindows) else { panic!("no window list") };
    windows.into_iter().find(|w| w.id == id).expect("the window listed")
}

/// Where window `id` is on screen: its frame.
fn frame(rig: &Rig, id: u64) -> smithay::utils::Rectangle<i32, smithay::utils::Logical> {
    rig.state.space.element_geometry(&window(rig, id)).expect("the window on screen")
}

/// Where each of `ids` that shows content now is, if it wasn't seen
/// showing before: where it was first shown.
fn first_shown(rig: &Rig, ids: &[u64], first: &mut HashMap<u64, smithay::utils::Point<i32, smithay::utils::Logical>>) {
    for w in rig.state.space.elements().filter(|w| ids.contains(&w.id()) && w.content_size().w > 0) {
        if let Some(g) = rig.state.space.element_geometry(w) {
            first.entry(w.id()).or_insert(g.loc);
        }
    }
}

/// What `list_windows` says of the windows on screen, front first, with
/// each one's group and tab, and the workspace shown: the record of a
/// case for its designer.
fn record(rig: &mut Rig, case: &str) {
    let (Reply::Windows { windows }, _) = rig.ask(&Request::ListWindows) else { panic!("no window list") };
    let (Reply::Workspaces { current, .. }, _) = rig.ask(&Request::Workspaces) else { panic!("no workspaces") };
    let mut shown: Vec<_> = windows.iter().filter_map(|w| Some((w.stack?, w))).collect();
    shown.sort_by_key(|(stack, _)| *stack);
    println!("RECORD {case}: workspace {current} shown");
    for (stack, w) in shown {
        let tab = w.group.map(|g| format!(", group {g} tab {}", w.tab.map_or("none".into(), |t| t.to_string()))).unwrap_or_default();
        println!("RECORD   stack {stack}: {} (workspace {}){tab}{}", w.title, w.workspace, if w.focused { ", keyboard" } else { "" });
    }
}

/// A group's new windows come up in the order of their places whatever
/// order their surfaces came in: the front one with the keyboard, the
/// others under it without it, never having had it on the way (each
/// opened behind, under the window with the keyboard then, the front one
/// too). With no window to go under, each opens in front, still without
/// it.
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
        assert_eq!((top(&rig, 1), focused(&rig)), (vec![o], Some(o)), "a window of the act came over the window with the keyboard, or took it, before the act came up");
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
        assert_eq!(focused(&rig), Some(o), "the later window, put back where it had the keyboard, took it");
        assert_eq!((active(&rig, o), active(&rig, b_id)), (true, false), "the later window, put back where it was the active one, was made it");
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
        let (m1, m2) = (mail.open(&mut rig), mail.open(&mut rig));
        let panel = stack(&mut rig, m2);
        tracker.entered(&mut rig);
        let act = tracker.group();
        let (w, n) = (tracker.surface(), tracker.surface());
        tracker.add(&act, n, 1);
        let n_id = tracker.make(&mut rig, n);
        assert_eq!(top(&rig, 3), vec![panel, m1, n_id], "a window opened behind came over the stack with the keyboard");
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
        tracker.draw(&mut rig, b);
        tracker.draw(&mut rig, a);
        assert!(rig.state.waiting_for_display.iter().any(|w| w.id() == b_id), "B isn't waiting for its display");
        assert_eq!(focused(&rig), Some(o), "A took the keyboard before its act came up");
        rig.state.display_wait_until = Some(Instant::now());
        rig.state.displays_changed();
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![a_id, b_id], Some(a_id)), "the act not raised once B was placed");
        assert!(!tracker.entered(&mut rig).contains(&b), "B had the keyboard");
    });
}

#[test]
fn a_dialog_shown_before_its_parents_display_returns_follows_unless_moved() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_dialog_shown_before_its_parents_display_returns_follows_unless_moved", || {
        let mut rig = Rig::start();
        let mut before = Program::connect(&mut rig, "olo.test.editor", false);
        before.open(&mut rig);
        before.quit(&mut rig);
        let saved = rig.state.layout.iter_mut().find(|p| p.title == "olo.test.editor 0").unwrap();
        saved.screen = Some(("DP-9".into(), [0, 0, WIDTH, HEIGHT]));
        saved.screen_key = None;
        saved.focused = false;
        saved.x = 170;
        saved.y = 90;
        rig.state.display_wait_until = Some(Instant::now() + Duration::from_secs(3600));

        // Other Wayland clients can draw their dialogs while the parent
        // waits. Olo's own dialogs stay hidden until it has a place.
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        editor.heard.hold = true;
        let (parent, first, second) = (editor.surface(), editor.surface(), editor.surface());
        let document = editor.begin(&mut rig, parent);
        editor.draw(&mut rig, parent);
        assert!(rig.state.waiting_for_display.iter().any(|w| w.id() == document));
        let waiting = editor.begin_child(&mut rig, first, Some(parent));
        editor.draw(&mut rig, first);
        let moved = editor.begin_child(&mut rig, second, Some(parent));
        editor.draw(&mut rig, second);
        let there = frame(&rig, moved);
        rig.request_ok(Request::Place { id: moved, frame: olo_protocol::Frame { x: 35, y: 50, width: there.size.w, height: there.size.h } });
        let moved_window = window(&rig, moved);
        rig.state.glide_finish(&moved_window);
        let kept = frame(&rig, moved);
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let front = other.open(&mut rig);
        rig.request_ok(Request::Activate { id: front });
        assert_eq!((top(&rig, 1), focused(&rig)), (vec![front], Some(front)));
        rig.state.display_wait_until = Some(Instant::now());
        rig.state.displays_changed();
        assert_eq!(frame(&rig, moved), kept);
        assert_eq!((top(&rig, 1), focused(&rig)), (vec![front], Some(front)));
        assert_eq!(frame(&rig, waiting).loc, crate::layout::over_parent(frame(&rig, document), frame(&rig, waiting).size));
    });
}

#[test]
fn an_alert_follows_its_tiled_parent_but_a_repositioned_panel_stays_put() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_alert_follows_its_tiled_parent_but_a_repositioned_panel_stays_put", || {
        let mut rig = Rig::start();
        rig.state.plug_display("DSI-2", false).unwrap();
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        editor.heard.follow = true;
        let (parent, panel, alert) = (editor.surface(), editor.surface(), editor.surface());
        let id = editor.make(&mut rig, parent);
        for n in [panel, alert] {
            editor.heard.sizes.push((editor.heard.surfaces[n].clone(), (128, 72)));
        }
        editor.begin_child(&mut rig, panel, Some(parent));
        let moved = editor.drawn(&mut rig, panel);
        let size = frame(&rig, moved).size;
        rig.request_ok(Request::Place { id: moved, frame: olo_protocol::Frame { x: 23, y: 33, width: size.w, height: size.h } });
        let panel_window = window(&rig, moved);
        rig.state.glide_finish(&panel_window);
        editor.sync(&mut rig);
        let kept = frame(&rig, moved);
        editor.begin_alert(&mut rig, alert, Some(parent));
        let question = editor.drawn(&mut rig, alert);
        let owner = window(&rig, id);
        let mut seen = Vec::new();
        let mut expected = Vec::new();
        let mut inspect = |rig: &mut Rig, label| {
            rig.state.glide_finish(&owner);
            // The parent receives its configure, then app_server receives its new buffer.
            editor.sync(rig);
            editor.sync(rig);
            tick(rig);
            let p = frame(rig, id);
            let a = frame(rig, question);
            assert_eq!(frame(rig, moved), kept, "the panel moved at {label}");
            assert_eq!(focused(rig), Some(question), "the alert lost focus at {label}");
            seen.push((label, a.loc));
            expected.push((label, crate::layout::over_parent(p, a.size)));
            p
        };
        let first = inspect(&mut rig, "open");
        let tile = |x| Request::Arrange { windows: vec![olo_protocol::Placement { id, x, y: 0.0, w: 0.5, h: 1.0 }] };
        rig.request_ok(tile(0.0));
        let left = inspect(&mut rig, "left");
        rig.request_ok(tile(0.5));
        let right = inspect(&mut rig, "right");
        assert!(right.loc.x > first.loc.x && right.loc.x > left.loc.x);
        // Before the refit the old dialog would be off the right side of the screen.
        rig.request_ok(Request::ConfigureOutput { mode_preview: None, name: "DSI-1".into(), config: olo_protocol::OutputConfig { scale: Some(1.5), ..Default::default() } });
        let scaled = inspect(&mut rig, "scale");
        assert!(scaled.size.w < right.size.w, "scale refit {right:?} to {scaled:?}, dialog moves {seen:?}, expected {expected:?}");
        assert_eq!(seen, expected);
    });
}

#[test]
fn arrange_refuses_two_places_for_one_tab_group_before_moving_any_windows() {
    isolated("input_handler::touch_input_tests::raise_group_tests::arrange_refuses_two_places_for_one_tab_group_before_moving_any_windows", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.editor", true);
        let mut other = Program::connect(&mut rig, "olo.test.other", true);
        let (a, b, c) = (app.open(&mut rig), app.open(&mut rig), other.open(&mut rig));
        tick(&mut rig);
        assert!(rig.state.behind_in_group(&window(&rig, a)));
        let before = frame(&rig, c);
        let place = |id, x| olo_protocol::Placement { id, x, y: 0.0, w: 0.25, h: 1.0 };
        for last in [b, a] {
            let (reply, _) = rig.ask(&Request::Arrange { windows: vec![place(c, 0.0), place(b, 0.25), place(last, 0.5)] });
            assert!(matches!(reply, Reply::Error { .. }), "{reply:?}");
            let untouched = window(&rig, c);
            rig.state.glide_finish(&untouched);
            assert_eq!(frame(&rig, c), before);
        }
        rig.request_ok(Request::Arrange { windows: vec![place(c, 0.0), place(b, 0.25)] });
    });
}

#[test]
fn a_group_waiting_for_its_display_uses_the_last_buffers_committed() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_group_waiting_for_its_display_uses_the_last_buffers_committed", || {
        use crate::shell::groups::{GroupKey, Grouping};
        let mut rig = Rig::start();
        let app = "olo.test.notes";
        let mut before = Program::connect(&mut rig, app, false);
        let ids = [before.open(&mut rig), before.open(&mut rig)];
        let places = ids.map(|id| {
            let mut place = rig.state.placement_of(&window(&rig, id), None).unwrap();
            place.client = None;
            place.screen = Some(("DP-9".into(), [0, 0, WIDTH, HEIGHT]));
            place.screen_key = None;
            place.grouping = Grouping::With(GroupKey::Id(42));
            place
        });
        before.quit(&mut rig);
        rig.state.layout = places.into();
        rig.state.display_wait_until = Some(Instant::now() + Duration::from_secs(3600));

        let mut notes = Program::connect(&mut rig, app, false);
        notes.heard.hold = true;
        let (a, b) = (notes.surface(), notes.surface());
        let a_id = notes.begin(&mut rig, a);
        notes.draw(&mut rig, a);
        let b_id = notes.begin(&mut rig, b);
        notes.draw(&mut rig, b);
        assert_eq!(rig.state.waiting_for_display.len(), 2);
        let size = (WIDTH / 3, HEIGHT / 3);
        notes.heard.sizes.push((notes.heard.surfaces[a].clone(), size));
        notes.draw(&mut rig, a);
        notes.unmap(&mut rig, b);
        rig.state.display_wait_until = Some(Instant::now());
        rig.state.displays_changed();
        tick(&mut rig);
        let (ready, gone) = (window(&rig, a_id), window(&rig, b_id));
        assert_eq!((ready.content_size().w, ready.content_size().h), size);
        assert_eq!(tabs(&rig, a_id).len(), 2);
        assert!(!ready.tab_only() && gone.tab_only(), "the window that withdrew its buffer covered the ready tab");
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
        // ready, P made last (none of them takes the keyboard till its
        // act comes up). [M, N] is ready first and is raised, then [P],
        // in front.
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
        assert!(![m_id, n_id, p_id].map(Some).contains(&focused(&rig)), "a window of an act took the keyboard before its act came up");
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

        // B of an act not raised yet draws before A, the keyboard still
        // on the window that had it.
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
        assert_eq!((front(&rig)[0], focused(&rig)), (o, Some(o)), "B of an act not raised yet, put back where it was, came in front");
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

/// The window that has the keyboard as an act's first window opens, a
/// later window of the act, keeps it and stays the active window as the
/// first window is put back where it was, after a restart (as windows
/// come back) and when its app came back on its own: the keyboard passes
/// through no window on the way. The act gives them to the first.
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
            assert_eq!((focused(&rig), active(&rig, a_id), active(&rig, b_id)), (Some(b_id), false, true), "{case}: A had the keyboard or was the active window before its act came up");
            assert_eq!(app.entered(&mut rig), Vec::<usize>::new(), "{case}: the keyboard went through a window on the way");
            app.draw(&mut rig, c);
            assert_eq!((focused(&rig), app.entered(&mut rig)), (Some(a_id), vec![a]), "{case}: the act didn't give A the keyboard");
            programs.push(app);
        }
    });
}

/// Alerts opened over a new folder before it shows, drawn before it and
/// the front one first (an act's alerts of what isn't there, as
/// Tracker's reveal opens them), show only once the folder is placed,
/// and over it where it stays: in the group of tabs it goes into, the
/// lower alert over it and the front one at the lower one's x, a tab
/// and 8 points under it, and nowhere else first. The folder is listed
/// as not placed until it is (`WindowInfo::unplaced`). A chain over a
/// window that closes before it draws opens in the middle of the
/// display, the front alert over the lower one, where they stay.
#[test]
fn alerts_drawn_before_their_window_show_only_over_it() {
    isolated("input_handler::touch_input_tests::raise_group_tests::alerts_drawn_before_their_window_show_only_over_it", || {
        use olo_theme::deco::TAB_HEIGHT;
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        // Tracker's group of tabs of two windows, so the folder joins a
        // group already there and moves to it, as in a person's session.
        // The keyboard is in another app.
        let papers = tracker.open(&mut rig);
        tracker.open(&mut rig);
        tick(&mut rig);
        other.open(&mut rig);
        tracker.entered(&mut rig);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (folder, lower, front) = (tracker.surface(), tracker.surface(), tracker.surface());
        tracker.add(&act, front, 0);
        tracker.add(&act, lower, 1);
        tracker.add(&act, folder, 2);
        let folder_id = tracker.begin(&mut rig, folder);
        let lower_id = tracker.begin_alert(&mut rig, lower, Some(folder));
        let front_id = tracker.begin_alert(&mut rig, front, Some(lower));
        act.done();
        tracker.sync(&mut rig);
        assert!(listed(&mut rig, folder_id).unplaced, "a window not placed yet wasn't listed so");
        let mut first = HashMap::new();
        for n in [front, lower, folder] {
            tracker.draw(&mut rig, n);
            first_shown(&rig, &[lower_id, front_id], &mut first);
        }
        tick(&mut rig);
        let (folder_at, lower_at, front_at) = (frame(&rig, folder_id), frame(&rig, lower_id), frame(&rig, front_id));
        assert_eq!(folder_at.loc, frame(&rig, papers).loc, "the folder isn't in Tracker's group of tabs");
        assert_eq!(lower_at.loc, crate::layout::over_parent(folder_at, lower_at.size), "the lower alert isn't over the folder");
        assert_eq!(front_at.loc, (lower_at.loc.x, lower_at.loc.y + TAB_HEIGHT + 8).into(), "the front alert isn't at the lower one's x, a tab and 8 points under it");
        assert_eq!(first, HashMap::from([(lower_id, lower_at.loc), (front_id, front_at.loc)]), "an alert was shown somewhere else first");
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![front_id, lower_id, folder_id], Some(front_id)));
        assert_eq!(tracker.entered(&mut rig), vec![front], "another window had the keyboard on the way");
        assert!(!listed(&mut rig, folder_id).unplaced, "the folder placed was listed as not placed");

        // A chain over a window that closes before it draws.
        let (gone, under, over) = (tracker.surface(), tracker.surface(), tracker.surface());
        tracker.begin(&mut rig, gone);
        let under_id = tracker.begin_alert(&mut rig, under, Some(gone));
        let over_id = tracker.begin_alert(&mut rig, over, Some(under));
        let mut first = HashMap::new();
        tracker.draw(&mut rig, over);
        first_shown(&rig, &[under_id, over_id], &mut first);
        tracker.draw(&mut rig, under);
        first_shown(&rig, &[under_id, over_id], &mut first);
        assert!(first.is_empty(), "an alert showed before the window it goes over was placed");
        tracker.close(&mut rig, gone);
        first_shown(&rig, &[under_id, over_id], &mut first);
        tick(&mut rig);
        let (under_at, over_at) = (frame(&rig, under_id), frame(&rig, over_id));
        let output = rig.state.space.outputs().next().cloned().unwrap();
        let (screen, usable) = (rig.state.space.output_geometry(&output).unwrap(), rig.state.usable_area(&output).unwrap());
        let middle = (screen.loc.x + (screen.size.w - under_at.size.w) / 2).min(usable.loc.x + usable.size.w - under_at.size.w).max(usable.loc.x);
        assert_eq!(under_at.loc.x, middle, "the lower alert isn't in the middle of the display");
        assert_eq!(over_at.loc, (under_at.loc.x, under_at.loc.y + TAB_HEIGHT + 8).into(), "the front alert isn't over the lower one");
        assert_eq!(first, HashMap::from([(under_id, under_at.loc), (over_id, over_at.loc)]), "an alert was shown somewhere else first");
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![over_id, under_id], Some(over_id)));
    });
}

/// A new folder of an act opening behind its app's window with the
/// keyboard, its alert drawn before it: as the folder draws it goes into
/// that window's group of tabs, its alert over it, and the act comes up
/// once the group is settled, the alert in front with the keyboard and
/// the folder under it in the group's frame.
#[test]
fn a_folder_joining_its_group_as_it_draws_comes_up_with_its_alert_once_grouped() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_folder_joining_its_group_as_it_draws_comes_up_with_its_alert_once_grouped", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let papers = tracker.open(&mut rig);
        tracker.entered(&mut rig);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (folder, alert) = (tracker.surface(), tracker.surface());
        tracker.add(&act, alert, 0);
        tracker.add(&act, folder, 1);
        let folder_id = tracker.begin(&mut rig, folder);
        let alert_id = tracker.begin_alert(&mut rig, alert, Some(folder));
        act.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, alert);
        tracker.draw(&mut rig, folder);
        tick(&mut rig);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![alert_id, folder_id, papers], Some(alert_id)), "the act isn't up over the group");
        assert_eq!(frame(&rig, folder_id).loc, frame(&rig, papers).loc, "the folder isn't in the group's frame");
        assert_eq!(frame(&rig, alert_id).loc, crate::layout::over_parent(frame(&rig, folder_id), frame(&rig, alert_id).size), "the alert isn't over the folder");
    });
}

/// An act of a folder minimized on Tracker's workspace, not shown, and
/// the two alerts over it of what isn't there: the alerts go to the
/// folder's workspace with it, and the display goes there with the act,
/// the front alert in front with the keyboard, the lower one under it
/// and the folder, no longer minimized, under that. Each OK hands the
/// keyboard down, to the lower alert and then to the folder. So drawn
/// front first, and lower first with a turn before the front one draws:
/// taken along to the folder's workspace before it has drawn, the front
/// alert is still let draw (the kit draws nothing told it is out of
/// sight), so the act comes up.
#[test]
fn alerts_over_a_folder_put_away_come_up_with_it_where_it_is() {
    isolated("input_handler::touch_input_tests::raise_group_tests::alerts_over_a_folder_put_away_come_up_with_it_where_it_is", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        rig.state.settings.tiling.app_workspaces.push(AppWorkspace { app_id: "olo.test.tracker".into(), workspace: 1 });
        let o = other.open(&mut rig);
        let display = rig.state.display_of(&window(&rig, o)).unwrap();
        // (Opened where it is seen: the rig waits for it to show.)
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: Some(display.name()) });
        let folder = tracker.surface();
        let folder_id = tracker.make(&mut rig, folder);
        tracker.heard.hold = true;
        for lower_first in [false, true] {
            rig.request_ok(Request::Minimize { id: folder_id });
            rig.request_ok(Request::SwitchWorkspace { index: 0, output: Some(display.name()) });
            rig.request_ok(Request::Activate { id: o });
            assert_eq!((rig.state.workspace_of(&window(&rig, folder_id)), rig.state.showing(&display)), (1, 0), "the folder isn't away on Tracker's workspace");
            tracker.entered(&mut rig);
            let act = tracker.group();
            let (lower, front) = (tracker.surface(), tracker.surface());
            tracker.add(&act, front, 0);
            tracker.add(&act, lower, 1);
            tracker.add(&act, folder, 2);
            let lower_id = tracker.begin_alert(&mut rig, lower, Some(folder));
            let front_id = tracker.begin_alert(&mut rig, front, Some(lower));
            act.done();
            tracker.sync(&mut rig);
            if lower_first {
                tracker.draw(&mut rig, lower);
                tick(&mut rig);
                tracker.draw(&mut rig, front);
            } else {
                tracker.draw(&mut rig, front);
                tracker.draw(&mut rig, lower);
            }
            tick(&mut rig);
            let raised = (rig.state.showing(&display), top(&rig, 3), focused(&rig), window(&rig, folder_id).meta().minimized.get());
            assert_eq!(raised, (1, vec![front_id, lower_id, folder_id], Some(front_id), false), "the act not on the folder's workspace, shown (lower first: {lower_first})");
            assert_eq!(frame(&rig, lower_id).loc, crate::layout::over_parent(frame(&rig, folder_id), frame(&rig, lower_id).size), "the lower alert isn't over the folder");
            assert_eq!(tracker.entered(&mut rig), vec![front], "another window had the keyboard on the way");
            tracker.close(&mut rig, front);
            assert_eq!(focused(&rig), Some(lower_id), "OK didn't hand the keyboard to the lower alert");
            tracker.close(&mut rig, lower);
            assert_eq!(focused(&rig), Some(folder_id), "OK didn't hand the keyboard to the folder");
            assert_eq!(tracker.entered(&mut rig), vec![lower, folder]);
        }
    });
}

/// A window an act brings up under its front (`bring_under`) takes the
/// alerts over it along, directly over it and in their order, never
/// over the act's front nor made active: as the act comes up and at
/// every turn after. An alert of a superseded act drawn after goes
/// directly over its folder as it first shows, never over the front.
#[test]
fn a_window_brought_up_under_an_acts_front_keeps_its_alerts_directly_over_it() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_brought_up_under_an_acts_front_keeps_its_alerts_directly_over_it", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        // A folder, an alert over it and another over that; then another
        // app's window in front with the keyboard.
        let (folder, older, newer) = (tracker.surface(), tracker.surface(), tracker.surface());
        let folder_id = tracker.make(&mut rig, folder);
        tracker.begin_alert(&mut rig, older, Some(folder));
        let older_id = tracker.drawn(&mut rig, older);
        tracker.begin_alert(&mut rig, newer, Some(older));
        let newer_id = tracker.drawn(&mut rig, newer);
        let o = other.open(&mut rig);
        assert_eq!(top(&rig, 4), vec![o, newer_id, older_id, folder_id]);
        tracker.entered(&mut rig);

        // An act of a new window in front and the folder under it.
        let act = tracker.group();
        let new = tracker.surface();
        tracker.add(&act, new, 0);
        tracker.add(&act, folder, 1);
        let new_id = tracker.make(&mut rig, new);
        act.done();
        tracker.sync(&mut rig);
        let raised = vec![new_id, newer_id, older_id, folder_id, o];
        assert_eq!((top(&rig, 5), focused(&rig)), (raised.clone(), Some(new_id)), "as the act came up");
        tick(&mut rig);
        assert_eq!((top(&rig, 5), focused(&rig)), (raised, Some(new_id)), "at the next turn");
        assert!(!active(&rig, newer_id) && !active(&rig, older_id), "an alert was made the active window");
        assert_eq!(tracker.entered(&mut rig), vec![new], "another window had the keyboard on the way");

        // An alert over the folder at a place of an act a newer one has
        // superseded, drawn after: directly over the folder as it first
        // shows, never over the front, and not made active.
        // (The alert's window made as the kit makes it, after the newer
        // act came up: `RaisePlace`.)
        let older = tracker.group();
        let late = tracker.surface();
        tracker.add(&older, folder, 1);
        let newer = tracker.group();
        tracker.add(&newer, new, 0);
        newer.done();
        tracker.sync(&mut rig);
        tracker.add(&older, late, 0);
        let late_id = tracker.begin_alert(&mut rig, late, Some(folder));
        older.done();
        tracker.draw(&mut rig, late);
        let over = vec![new_id, newer_id, older_id, late_id, folder_id, o];
        assert_eq!((top(&rig, 6), focused(&rig), active(&rig, late_id)), (over.clone(), Some(new_id), false), "as the superseded alert first showed");
        tick(&mut rig);
        assert_eq!((top(&rig, 6), focused(&rig), active(&rig, late_id)), (over, Some(new_id), false), "at the next turn");
        assert!(!tracker.entered(&mut rig).contains(&late), "the superseded alert took the keyboard");
    });
}

/// An alert naming no parent, at a place of an act a newer one has
/// superseded (opened on its own because the folder it was to go over
/// closed first), opens in the middle of the display but behind the
/// newer act's window, without the keyboard and not made active, and
/// stays there at the next turn, though its app's alerts are kept over
/// its windows. Given the keyboard, it comes over them.
#[test]
fn a_parentless_alert_of_a_superseded_act_stays_behind() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_parentless_alert_of_a_superseded_act_stays_behind", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        other.open(&mut rig);
        tracker.heard.hold = true;
        // (The act stays open while its alert has yet to open at its
        // place, as the kit's does: `RaisePlace`.)
        let older = tracker.group();
        let (folder, alert) = (tracker.surface(), tracker.surface());
        tracker.add(&older, folder, 1);
        tracker.begin(&mut rig, folder);
        // A newer act comes up first.
        let newer = tracker.group();
        let new = tracker.surface();
        tracker.add(&newer, new, 0);
        let new_id = tracker.begin(&mut rig, new);
        newer.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, new);
        assert_eq!(focused(&rig), Some(new_id));
        tracker.entered(&mut rig);
        // The folder closes before the alert opens over it: it opens at
        // its place naming no parent.
        tracker.close(&mut rig, folder);
        tracker.add(&older, alert, 0);
        let alert_id = tracker.begin_alert(&mut rig, alert, None);
        older.done();
        tracker.draw(&mut rig, alert);
        tick(&mut rig);
        assert_eq!((front(&rig)[0], focused(&rig), active(&rig, alert_id)), (new_id, Some(new_id), false), "the superseded act's alert came in front");
        assert_eq!(tracker.entered(&mut rig), Vec::<usize>::new(), "the superseded act's alert took the keyboard");
        rig.request_ok(Request::Activate { id: alert_id });
        tick(&mut rig);
        assert_eq!((front(&rig)[0], focused(&rig)), (alert_id, Some(alert_id)));
    });
}

/// A window on every workspace, minimized, brought up by an act while
/// the display shows another workspace than the one it was minimized
/// on: it comes up where the display is, which stays there, at the act's
/// front with the keyboard and at a later place under it.
#[test]
fn a_window_on_every_workspace_comes_up_where_the_display_is() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_on_every_workspace_comes_up_where_the_display_is", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        let (recipes, notes) = (tracker.surface(), tracker.surface());
        let recipes_id = tracker.make(&mut rig, recipes);
        let notes_id = tracker.make(&mut rig, notes);
        let display = rig.state.display_of(&window(&rig, recipes_id)).unwrap();
        for id in [recipes_id, notes_id] {
            rig.state.set_all_workspaces(&window(&rig, id), true);
            rig.request_ok(Request::Minimize { id });
        }
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: Some(display.name()) });
        // Another app's window on that workspace with the keyboard.
        let o = other.open(&mut rig);
        assert_eq!((rig.state.showing(&display), focused(&rig)), (1, Some(o)));
        tracker.entered(&mut rig);

        // At the front.
        let act = tracker.group();
        tracker.add(&act, recipes, 0);
        act.done();
        tracker.sync(&mut rig);
        let shown = (rig.state.showing(&display), front(&rig)[0], focused(&rig), window(&rig, recipes_id).meta().minimized.get());
        assert_eq!(shown, (1, recipes_id, Some(recipes_id), false), "at the act's front");
        // At a later place.
        let act = tracker.group();
        let new = tracker.surface();
        tracker.add(&act, new, 0);
        tracker.add(&act, notes, 1);
        let new_id = tracker.make(&mut rig, new);
        act.done();
        tracker.sync(&mut rig);
        let shown = (rig.state.showing(&display), top(&rig, 2), focused(&rig), window(&rig, notes_id).meta().minimized.get());
        assert_eq!(shown, (1, vec![new_id, notes_id], Some(new_id), false), "at a later place");
        assert_eq!(tracker.entered(&mut rig), vec![recipes, new]);
    });
}

/// A window put away before it drew (minimized), in no act, is placed
/// as it draws, though away: shown again, it is where it was placed,
/// with nothing more drawn. The keyboard stays where it was. A window
/// naming a parent away on another workspace goes there with it, not
/// minimized: it shows over it when the display goes there.
#[test]
fn a_window_away_as_it_draws_is_placed_where_it_will_show() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_away_as_it_draws_is_placed_where_it_will_show", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut notes = Program::connect(&mut rig, "olo.test.notes", false);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.notes".into());
        let o = other.open(&mut rig);
        let display = rig.state.display_of(&window(&rig, o)).unwrap();
        notes.heard.hold = true;
        let away = notes.surface();
        let away_id = notes.begin(&mut rig, away);
        rig.request_ok(Request::Minimize { id: away_id });
        rig.request_ok(Request::Activate { id: o });
        notes.draw(&mut rig, away);
        assert!(window(&rig, away_id).meta().placed.get(), "a window drawn while minimized wasn't placed");
        assert_eq!(focused(&rig), Some(o), "a window drawn while minimized took the keyboard");
        rig.request_ok(Request::Activate { id: away_id });
        assert_eq!((front(&rig)[0], window(&rig, away_id).content_size()), (away_id, (WIDTH / 2, HEIGHT / 2).into()));

        // A window on workspace 1, and its dialog drawn while the display
        // shows 0.
        rig.request_ok(Request::MoveToWorkspace { id: away_id, index: 1, output: None });
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: Some(display.name()) });
        let dialog = notes.surface();
        let dialog_id = notes.begin_child(&mut rig, dialog, Some(away));
        notes.draw(&mut rig, dialog);
        let away_from =
            |rig: &Rig| (rig.state.workspace_of(&window(rig, dialog_id)), window(rig, dialog_id).meta().minimized.get(), rig.state.space.element_location(&window(rig, dialog_id)).is_some());
        assert_eq!(away_from(&rig), (1, false, false), "the dialog stayed where its window isn't");
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: Some(display.name()) });
        assert_eq!(top(&rig, 2), vec![dialog_id, away_id], "the dialog isn't over its window where it went");
    });
}

/// The tabs of window `id`'s group, in their order, by id.
fn tabs(rig: &Rig, id: u64) -> Vec<u64> {
    crate::shell::groups::in_tab_order(&rig.state.groups.mates(&window(rig, id))).iter().map(|w| w.id()).collect()
}

/// Where window `id` is in the space (its location, not its frame).
fn at(rig: &Rig, id: u64) -> smithay::utils::Point<i32, smithay::utils::Logical> {
    rig.state.space.element_location(&window(rig, id)).expect("the window on screen")
}

/// Two alerts of an act drawn before the window they both name: each
/// held for it, and the act comes up only once both are placed over it,
/// the one at the first place in front with the keyboard.
#[test]
fn alerts_held_for_their_window_come_up_in_their_acts_order() {
    isolated("input_handler::touch_input_tests::raise_group_tests::alerts_held_for_their_window_come_up_in_their_acts_order", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        other.open(&mut rig);
        tracker.entered(&mut rig);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (folder, later, first) = (tracker.surface(), tracker.surface(), tracker.surface());
        tracker.add(&act, first, 0);
        tracker.add(&act, later, 1);
        tracker.add(&act, folder, 2);
        let folder_id = tracker.begin(&mut rig, folder);
        let later_id = tracker.begin_alert(&mut rig, later, Some(folder));
        let first_id = tracker.begin_alert(&mut rig, first, Some(folder));
        act.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, later);
        tracker.draw(&mut rig, first);
        assert!(!front(&rig).iter().any(|id| [later_id, first_id].contains(id)), "an alert showed before its window was placed");
        tracker.draw(&mut rig, folder);
        tick(&mut rig);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![first_id, later_id, folder_id], Some(first_id)));
        assert_eq!(tracker.entered(&mut rig), vec![first], "another window had the keyboard on the way");
    });
}

/// A window put in another's group by hand takes the group's frame, and
/// its alert goes over it there, not left where the window was.
#[test]
fn an_alert_goes_over_its_window_put_in_a_group_by_hand() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_alert_goes_over_its_window_put_in_a_group_by_hand", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", false);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.notes".into());
        let (a, b, alert) = (notes.surface(), notes.surface(), notes.surface());
        let a_id = notes.make(&mut rig, a);
        let b_id = notes.make(&mut rig, b);
        notes.begin_alert(&mut rig, alert, Some(b));
        let alert_id = notes.drawn(&mut rig, alert);
        assert_ne!(frame(&rig, a_id).loc, frame(&rig, b_id).loc, "the two windows opened in one place");
        rig.request_ok(Request::GroupWindow { id: b_id, with: a_id, index: None });
        tick(&mut rig);
        assert_eq!(frame(&rig, b_id).loc, frame(&rig, a_id).loc, "the window isn't in the group's frame");
        assert_eq!(frame(&rig, alert_id).loc, crate::layout::over_parent(frame(&rig, b_id), frame(&rig, alert_id).size), "the alert isn't over its window");
    });
}

/// A window minimized before it drew, told it is out of sight, then
/// named in an act: told it isn't, so it draws, and the act brings it up
/// with the keyboard. Put out of its place by another window meanwhile,
/// it is told it is out of sight again.
#[test]
fn a_window_told_it_is_out_of_sight_draws_once_named_in_an_act() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_told_it_is_out_of_sight_draws_once_named_in_an_act", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        other.open(&mut rig);
        tracker.heard.hold = true;
        let folder = tracker.surface();
        let folder_id = tracker.begin(&mut rig, folder);
        rig.request_ok(Request::Minimize { id: folder_id });
        tick(&mut rig);
        tracker.sync(&mut rig);
        assert!(tracker.heard.suspended.contains(&tracker.heard.surfaces[folder]), "a window minimized before it drew wasn't told it is out of sight");
        let act = tracker.group();
        let suspended = |tracker: &mut Program, rig: &mut Rig| {
            tracker.sync(rig);
            tick(rig);
            tracker.sync(rig);
            tracker.heard.suspended.contains(&tracker.heard.surfaces[folder])
        };
        tracker.add(&act, folder, 0);
        assert!(!suspended(&mut tracker, &mut rig), "named in an act, it is still told it is out of sight");
        let stand_in = tracker.surface();
        tracker.add(&act, stand_in, 0);
        assert!(suspended(&mut tracker, &mut rig), "put out of its place in the act, it wasn't told it is out of sight again");
        tracker.add(&act, folder, 0);
        act.done();
        assert!(!suspended(&mut tracker, &mut rig), "named in the act again, it is still told it is out of sight");
        tracker.draw(&mut rig, folder);
        tick(&mut rig);
        assert_eq!((front(&rig)[0], focused(&rig), window(&rig, folder_id).meta().minimized.get()), (folder_id, Some(folder_id), false));
    });
}

/// A window moved to another display's workspace takes its alerts with
/// it: one still where it was put goes over it again on the new display,
/// one the person moved keeps its place beside it, one minimized stays
/// minimized there, and the one with the keyboard keeps it.
#[test]
fn a_window_moved_to_another_display_takes_its_alerts() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_moved_to_another_display_takes_its_alerts", || {
        let mut rig = Rig::start();
        let big = rig.attach_sized("DP-1", 2560, 1440);
        let mut notes = Program::connect(&mut rig, "olo.test.notes", false);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.notes".into());
        let (folder, kept, moved, away) = (notes.surface(), notes.surface(), notes.surface(), notes.surface());
        let folder_id = notes.make(&mut rig, folder);
        assert_ne!(rig.state.display_of(&window(&rig, folder_id)).as_ref(), Some(&big), "the window opened on the other display");
        let alert = |notes: &mut Program, rig: &mut Rig, n: usize| {
            notes.begin_alert(rig, n, Some(folder));
            notes.drawn(rig, n)
        };
        let kept_id = alert(&mut notes, &mut rig, kept);
        let moved_id = alert(&mut notes, &mut rig, moved);
        let away_id = alert(&mut notes, &mut rig, away);
        // One moved by the person, one minimized; the keyboard on the one
        // still where it was put.
        let by = smithay::utils::Point::from((40, 30));
        let moved_window = window(&rig, moved_id);
        let to = at(&rig, moved_id) + by;
        rig.state.space.relocate_element(&moved_window, to);
        rig.request_ok(Request::Minimize { id: away_id });
        rig.request_ok(Request::Activate { id: kept_id });
        let offset = frame(&rig, moved_id).loc - frame(&rig, folder_id).loc;
        let ws = rig.state.showing(&big);
        rig.state.move_to_display_workspace(&window(&rig, folder_id), &big, ws);
        tick(&mut rig);
        let folder_at = frame(&rig, folder_id);
        assert_eq!(rig.state.window_output(&window(&rig, folder_id)).as_ref(), Some(&big), "the window isn't on the other display");
        assert_eq!(frame(&rig, kept_id).loc, crate::layout::over_parent(folder_at, frame(&rig, kept_id).size), "the alert still where it was put isn't over its window");
        assert_eq!(frame(&rig, moved_id).loc, folder_at.loc + offset, "the alert the person moved didn't keep its place beside its window");
        let away = window(&rig, away_id);
        assert_eq!(
            (away.meta().minimized.get(), rig.state.display_of(&away).as_ref(), rig.state.workspace_of(&away)),
            (true, Some(&big), ws),
            "the minimized alert isn't minimized on the other display"
        );
        assert_eq!(focused(&rig), Some(kept_id), "the alert with the keyboard lost it");
    });
}

/// A dialog drawn while held for its window, then closed before that
/// draws: the keyboard it had as it opened goes back to its window.
#[test]
fn a_dialog_closed_while_held_hands_the_keyboard_back() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_dialog_closed_while_held_hands_the_keyboard_back", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", true);
        notes.heard.hold = true;
        let (folder, dialog) = (notes.surface(), notes.surface());
        let folder_id = notes.begin(&mut rig, folder);
        notes.begin_alert(&mut rig, dialog, Some(folder));
        notes.draw(&mut rig, dialog);
        notes.close(&mut rig, dialog);
        notes.draw(&mut rig, folder);
        tick(&mut rig);
        assert_eq!((front(&rig)[0], focused(&rig)), (folder_id, Some(folder_id)));
    });
}

#[test]
fn a_dialog_unmapped_while_held_hands_the_keyboard_to_a_drawn_window() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_dialog_unmapped_while_held_hands_the_keyboard_to_a_drawn_window", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.drawn", false);
        let fallback = other.open(&mut rig);
        let mut notes = Program::connect(&mut rig, "olo.test.notes", true);
        notes.heard.hold = true;
        let (parent, dialog) = (notes.surface(), notes.surface());
        notes.begin(&mut rig, parent);
        let dialog_id = notes.begin_alert(&mut rig, dialog, Some(parent));
        let held = window(&rig, dialog_id);
        notes.draw(&mut rig, dialog);
        assert!(rig.state.waiting_for_parent.contains(&held));
        assert!(!held.meta().no_buffer.get());
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        assert!(keyboard.current_focus().is_some_and(|focus| focus.is_of(&held)));

        notes.unmap(&mut rig, dialog);

        assert!(held.meta().no_buffer.get());
        assert!(keyboard.current_focus().is_some_and(|focus| focus.is_of(&window(&rig, fallback))), "the held dialog kept the keyboard after unmapping");
    });
}

/// A dialog minimized before it drew stays minimized however its window
/// came: drawn after it, already on a workspace not shown, or shown.
/// Only being shown by the person brings it up, over its window.
#[test]
fn a_dialog_minimized_before_it_drew_stays_minimized() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_dialog_minimized_before_it_drew_stays_minimized", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.notes".into());
        notes.heard.hold = true;
        let minimized = |rig: &Rig, id: u64| (window(rig, id).meta().minimized.get(), rig.state.space.element_location(&window(rig, id)).is_some());
        // Its window drawn after it.
        let (folder, dialog) = (notes.surface(), notes.surface());
        let folder_id = notes.begin(&mut rig, folder);
        let dialog_id = notes.begin_child(&mut rig, dialog, Some(folder));
        rig.request_ok(Request::Minimize { id: dialog_id });
        // (Made, the dialog took the keyboard, as a dialog does.)
        notes.entered(&mut rig);
        notes.draw(&mut rig, dialog);
        notes.draw(&mut rig, folder);
        tick(&mut rig);
        assert_eq!(minimized(&rig, dialog_id), (true, false), "drawn before its window");
        // Placed quietly: its window active with the keyboard, the dialog
        // never given either (code review, 2026-12-19, finding 6).
        assert_eq!((focused(&rig), active(&rig, folder_id), active(&rig, dialog_id)), (Some(folder_id), true, false), "the minimized dialog's window isn't active with the keyboard");
        assert!(!notes.entered(&mut rig).contains(&dialog), "the minimized dialog was given the keyboard as it was placed");
        // Its window on a workspace not shown.
        let (away, away_dialog) = (notes.surface(), notes.surface());
        let away_id = notes.begin(&mut rig, away);
        notes.draw(&mut rig, away);
        let display = rig.state.display_of(&window(&rig, away_id)).unwrap();
        rig.request_ok(Request::MoveToWorkspace { id: away_id, index: 1, output: None });
        let away_dialog_id = notes.begin_child(&mut rig, away_dialog, Some(away));
        rig.request_ok(Request::Minimize { id: away_dialog_id });
        notes.draw(&mut rig, away_dialog);
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: Some(display.name()) });
        tick(&mut rig);
        assert_eq!((minimized(&rig, away_dialog_id), rig.state.workspace_of(&window(&rig, away_dialog_id))), ((true, false), 1), "its window on another workspace");
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: Some(display.name()) });
        // Its window shown.
        let (shown, shown_dialog) = (notes.surface(), notes.surface());
        let shown_id = notes.begin(&mut rig, shown);
        notes.draw(&mut rig, shown);
        let shown_dialog_id = notes.begin_child(&mut rig, shown_dialog, Some(shown));
        rig.request_ok(Request::Minimize { id: shown_dialog_id });
        notes.draw(&mut rig, shown_dialog);
        tick(&mut rig);
        assert_eq!(minimized(&rig, shown_dialog_id), (true, false), "its window shown");
        rig.request_ok(Request::Activate { id: shown_dialog_id });
        assert_eq!(top(&rig, 2), vec![shown_dialog_id, shown_id], "shown, it isn't over its window");
        // A superseded act's dialog over the window with the keyboard,
        // minimized before it drew: the window keeps the keyboard.
        let (older, newer) = (notes.group(), notes.group());
        let (front_n, front_dialog) = (notes.surface(), notes.surface());
        let front_id = notes.begin(&mut rig, front_n);
        notes.draw(&mut rig, front_n);
        notes.add(&newer, front_n, 0);
        newer.done();
        notes.sync(&mut rig);
        tick(&mut rig);
        assert_eq!(focused(&rig), Some(front_id), "the newer act's window hasn't the keyboard");
        notes.add(&older, front_dialog, 0);
        let front_dialog_id = notes.begin_child(&mut rig, front_dialog, Some(front_n));
        rig.request_ok(Request::Minimize { id: front_dialog_id });
        notes.entered(&mut rig);
        notes.draw(&mut rig, front_dialog);
        older.done();
        notes.sync(&mut rig);
        tick(&mut rig);
        assert_eq!(
            (minimized(&rig, front_dialog_id), focused(&rig), active(&rig, front_id)),
            ((true, false), Some(front_id), true),
            "a superseded act's minimized dialog over the window with the keyboard"
        );
        assert!(!notes.entered(&mut rig).contains(&front_dialog), "a superseded act's minimized dialog was given the keyboard");
    });
}

/// A dialog's first content drawn with its buffer moved while it is held
/// for its window: nothing is moved that isn't on the screen, and once
/// its window draws it goes over it.
#[test]
fn a_dialog_moving_its_buffer_while_held_goes_over_its_window() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_dialog_moving_its_buffer_while_held_goes_over_its_window", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", true);
        notes.heard.hold = true;
        let (folder, dialog) = (notes.surface(), notes.surface());
        let folder_id = notes.begin(&mut rig, folder);
        let dialog_id = notes.begin_alert(&mut rig, dialog, Some(folder));
        notes.draw_at(&mut rig, dialog, (12, 8));
        notes.draw(&mut rig, folder);
        tick(&mut rig);
        assert_eq!(frame(&rig, dialog_id).loc, crate::layout::over_parent(frame(&rig, folder_id), frame(&rig, dialog_id).size));
    });
}

#[test]
fn unmapping_passes_the_keyboard_to_a_drawn_window_only_when_it_had_it() {
    isolated("input_handler::touch_input_tests::raise_group_tests::unmapping_passes_the_keyboard_to_a_drawn_window_only_when_it_had_it", || {
        let mut rig = Rig::start();
        let mut program = Program::connect(&mut rig, "olo.test.unmap", false);
        rig.state.settings.tiling.ungrouped_apps.push(program.app_id.into());
        let (back, next, active, undrawn) = (program.surface(), program.surface(), program.surface(), program.surface());
        program.make(&mut rig, back);
        let next_id = program.make(&mut rig, next);
        let active_id = program.make(&mut rig, active);
        program.heard.hold = true;
        let undrawn_id = program.begin(&mut rig, undrawn);
        let next_window = window(&rig, next_id);
        let active_window = window(&rig, active_id);
        let undrawn_window = window(&rig, undrawn_id);
        assert!(undrawn_window.meta().no_buffer.get());
        rig.state.focus_window(&active_window);
        rig.state.space.raise_element(&next_window, false);
        assert_eq!(focused(&rig), Some(active_id));

        program.unmap(&mut rig, back);
        assert_eq!(focused(&rig), Some(active_id), "unmapping an unfocused window moved the keyboard");

        rig.state.space.raise_element(&undrawn_window, false);
        program.unmap(&mut rig, active);
        assert!(active_window.meta().no_buffer.get());
        assert_eq!(focused(&rig), Some(next_id), "the keyboard did not go to the next drawn window");

        program.unmap(&mut rig, next);
        assert!(rig.state.seat.get_keyboard().unwrap().current_focus().is_none(), "a bufferless window took the keyboard");
    });
}

#[test]
fn a_remapped_tab_keeps_its_place_until_the_app_names_another_group() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_remapped_tab_keeps_its_place_until_the_app_names_another_group", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.folders", false);
        let a = app.open(&mut rig);
        tick(&mut rig);
        let n = app.surface();
        let b = app.make(&mut rig, n);
        tick(&mut rig);
        assert_eq!(tabs(&rig, b), [a, b]);
        app.unmap(&mut rig, n);
        app.sync(&mut rig);
        tick(&mut rig);
        assert!(window(&rig, b).content_size().w > 0 && window(&rig, b).has_ssd());
        assert_eq!(tabs(&rig, b), [a, b], "the tab reappeared on its own");
        assert_ne!(window(&rig, a).tab_only(), window(&rig, b).tab_only());
        app.windows[&n].1.set_app_id("olo.test.other".into());
        app.heard.surfaces[n].commit();
        app.sync(&mut rig);
        tick(&mut rig);
        assert!(tabs(&rig, b).is_empty(), "a new app ID still grouped with the previous app");
    });
}

#[test]
fn an_unmapped_tab_keeps_its_group_without_shrinking_its_neighbor() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_unmapped_tab_keeps_its_group_without_shrinking_its_neighbor", || {
        let mut rig = Rig::start();
        let mut left = Program::connect(&mut rig, "olo.test.left", false);
        let mut right = Program::connect(&mut rig, "olo.test.right", false);
        left.heard.follow = true;
        right.heard.follow = true;
        let a = left.open(&mut rig);
        let b = right.open(&mut rig);
        rig.request_ok(Request::GroupWindow { id: b, with: a, index: None });
        tick(&mut rig);
        let group = tabs(&rig, a);
        assert_eq!(group.len(), 2);
        let was = frame(&rig, a);
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let typing = editor.open(&mut rig);
        right.heard.hold = true;
        right.unmap(&mut rig, 0);
        tick(&mut rig);
        left.sync(&mut rig);
        left.sync(&mut rig);
        tick(&mut rig);
        let during = frame(&rig, a);
        right.windows[&0].1.set_app_id(right.app_id.to_owned());
        right.heard.surfaces[0].commit();
        right.draw(&mut rig, 0);
        tick(&mut rig);
        assert_eq!(tabs(&rig, b), group);
        assert_eq!((during, frame(&rig, a), focused(&rig)), (was, was, Some(typing)));
    });
}

#[test]
fn a_bundle_panel_uses_a_drawn_tab_when_its_carrier_unmaps_behind_another_app() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_bundle_panel_uses_a_drawn_tab_when_its_carrier_unmaps_behind_another_app", || {
        let mut rig = Rig::start();
        let mut a = Program::connect(&mut rig, "olo.test.one", false);
        let mut b = Program::connect(&mut rig, "olo.test.two", false);
        let (a_id, b_id) = (a.open(&mut rig), b.open(&mut rig));
        rig.request_ok(Request::GroupWindow { id: b_id, with: a_id, index: None });
        tick(&mut rig);
        let front = window(&rig, b_id);
        let ids = rig.state.bundle_frame(&front).unwrap().candidates(None).unwrap();
        rig.state.bundle_tabs(&front, &ids).unwrap();
        let owner = rig.state.focused_bundle().unwrap();
        let (client, other, mate) = if owner.id() == a_id { (&mut a, &mut b, b_id) } else { (&mut b, &mut a, a_id) };
        let mut editor = Program::connect(&mut rig, "olo.test.editor", false);
        let typing = editor.open(&mut rig);
        client.heard.hold = true;
        client.unmap(&mut rig, 0);
        tick(&mut rig);
        assert_eq!(focused(&rig), Some(typing));
        let mate = window(&rig, mate);
        assert!(owner.tab_only(), "the withdrawn tab still carries the panel");
        assert!(mate.decoration().bundle.as_ref().is_some_and(|slot| slot.panel), "the open panel did not move to the drawn tab");
        assert!(!mate.tab_only(), "the new panel carrier is still hidden");

        other.heard.hold = true;
        other.unmap(&mut rig, 0);
        tick(&mut rig);
        assert!(owner.tab_only() && mate.tab_only(), "a panel without a drawable tab stayed on screen");
        client.heard.surfaces[0].commit();
        client.draw(&mut rig, 0);
        tick(&mut rig);
        assert!(owner.has_ssd() && !owner.tab_only());
        assert!(owner.decoration().bundle.as_ref().is_some_and(|slot| slot.panel), "the panel did not return with the tab");
        assert_eq!(focused(&rig), Some(typing));
    });
}

#[test]
fn unmapping_the_bundles_keyboard_owner_hands_off_to_its_drawn_tab() {
    isolated("input_handler::touch_input_tests::raise_group_tests::unmapping_the_bundles_keyboard_owner_hands_off_to_its_drawn_tab", || {
        let mut rig = Rig::start();
        let mut one = Program::connect(&mut rig, "olo.test.unmap-one", false);
        let mut two = Program::connect(&mut rig, "olo.test.unmap-two", false);
        let one_id = one.open(&mut rig);
        let two_id = two.open(&mut rig);
        rig.request_ok(Request::GroupWindow { id: one_id, with: two_id, index: None });
        tick(&mut rig);
        let two_window = window(&rig, two_id);
        let candidates = rig.state.bundle_frame(&two_window).unwrap().candidates(None).unwrap();
        rig.state.bundle_tabs(&two_window, &candidates).unwrap();
        let owner = rig.state.focused_bundle().unwrap();
        let (program, surviving) = if owner.id() == one_id {
            (&mut one, two_id)
        } else {
            assert_eq!(owner.id(), two_id);
            (&mut two, one_id)
        };
        program.heard.hold = true;
        program.unmap(&mut rig, 0);
        assert!(owner.meta().no_buffer.get());
        assert_eq!(focused(&rig), Some(surviving), "the bundle did not hand the keyboard to its drawn tab");
        // Try the app Overview before a paint has updated the stack.
        use olo_protocol::SyntheticEvent as S;
        rig.state.synthetic_input(S::SwipeBegin { fingers: 3 });
        rig.state.synthetic_input(S::SwipeMove { dx: 0.0, dy: 40.0, ms: None });
        let preview = rig.state.overview_info();
        rig.state.synthetic_input(S::SwipeEnd { cancelled: true, ms: None });
        assert_eq!(preview.app, Some(window(&rig, surviving).app_id()));
        assert_eq!(preview.windows.iter().map(|w| w.id).collect::<Vec<_>>(), [surviving]);
        tick(&mut rig);
        assert_eq!(focused(&rig), Some(surviving), "the bundle frame took the keyboard back");
    });
}

#[test]
fn unmapping_a_window_can_return_the_keyboard_to_a_bundles_panel() {
    isolated("input_handler::touch_input_tests::raise_group_tests::unmapping_a_window_can_return_the_keyboard_to_a_bundles_panel", || {
        let mut rig = Rig::start();
        let mut one = Program::connect(&mut rig, "olo.test.panel-one", false);
        let mut two = Program::connect(&mut rig, "olo.test.panel-two", false);
        let one_id = one.open(&mut rig);
        let two_id = two.open(&mut rig);
        rig.request_ok(Request::GroupWindow { id: one_id, with: two_id, index: None });
        tick(&mut rig);
        let two_window = window(&rig, two_id);
        let candidates = rig.state.bundle_frame(&two_window).unwrap().candidates(None).unwrap();
        rig.state.bundle_tabs(&two_window, &candidates).unwrap();
        let panel = rig.state.focused_bundle().unwrap();
        assert!(panel.decoration().bundle.as_ref().is_some_and(|s| s.panel));

        let mut front = Program::connect(&mut rig, "olo.test.panel-front", false);
        let front_id = front.open(&mut rig);
        assert_eq!(focused(&rig), Some(front_id));
        front.heard.hold = true;
        front.unmap(&mut rig, 0);

        assert_eq!(rig.state.focused_bundle(), Some(panel.clone()), "the keyboard did not go to the visible bundle panel");
        tick(&mut rig);
        assert_eq!(rig.state.focused_bundle(), Some(panel.clone()));
        assert!(panel.decoration().bundle.as_ref().is_some_and(|s| s.panel), "focusing the panel opened a tab");
    });
}

#[test]
fn unmapping_a_bundles_panel_leaves_the_surviving_exposed_tab_visible() {
    use crate::shell::bundles::Target;

    isolated("input_handler::touch_input_tests::raise_group_tests::unmapping_a_bundles_panel_leaves_the_surviving_exposed_tab_visible", || {
        let mut rig = Rig::start();
        let mut a = Program::connect(&mut rig, "olo.test.bundle-a", false);
        let mut b = Program::connect(&mut rig, "olo.test.bundle-b", false);
        let mut c = Program::connect(&mut rig, "olo.test.bundle-c", false);
        let (a_id, b_id, c_id) = (a.open(&mut rig), b.open(&mut rig), c.open(&mut rig));
        rig.request_ok(Request::GroupWindow { id: b_id, with: a_id, index: None });
        rig.request_ok(Request::GroupWindow { id: c_id, with: a_id, index: None });
        tick(&mut rig);
        let a_window = window(&rig, a_id);
        let b_window = window(&rig, b_id);
        let candidates = rig.state.bundle_frame(&a_window).unwrap().candidates(None).unwrap();
        rig.state.bundle_tabs(&a_window, &candidates).unwrap();
        rig.state.restore(&b_window);
        rig.state.restore(&a_window);
        rig.state.open_bundle(&a_window).unwrap();
        assert_eq!(top(&rig, 2), [a_id, b_id]);
        assert_eq!(rig.state.focused_bundle(), Some(a_window.clone()));
        assert!(!b_window.frame_keyboard());
        let bundle = rig.state.bundles.of(a_id).unwrap();
        assert_eq!(bundle.target(), Target::Bundle);
        assert!(bundle.contains(c_id) && !bundle.contains(b_id));

        a.heard.hold = true;
        a.unmap(&mut rig, 0);
        tick(&mut rig);

        assert_eq!(focused(&rig), Some(b_id));
        assert!(!b_window.frame_keyboard(), "the panel came back over the surviving tab");
        let bundle = rig.state.bundles.of(b_id).unwrap();
        assert_eq!(bundle.target(), Target::Window(b_id));
        assert!(bundle.contains(c_id), "the other tab came out of the bundle");
    });
}

/// Two pairs of alerts that name no window (what a reveal couldn't find,
/// its folders gone), each with an alert over it, opened with another
/// app's window in front between them: the stack stays as it is turn
/// after turn.
#[test]
fn two_pairs_of_alerts_naming_no_window_keep_their_places() {
    isolated("input_handler::touch_input_tests::raise_group_tests::two_pairs_of_alerts_naming_no_window_keep_their_places", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let o = other.open(&mut rig);
        let pair = |tracker: &mut Program, rig: &mut Rig| {
            let (under, over) = (tracker.surface(), tracker.surface());
            tracker.begin_alert(rig, under, None);
            let under_id = tracker.drawn(rig, under);
            tracker.begin_alert(rig, over, Some(under));
            let over_id = tracker.drawn(rig, over);
            (under_id, over_id)
        };
        let first = pair(&mut tracker, &mut rig);
        rig.request_ok(Request::Activate { id: o });
        let second = pair(&mut tracker, &mut rig);
        tick(&mut rig);
        let stack = top(&rig, 5);
        for turn in 1..=5 {
            tick(&mut rig);
            assert_eq!(top(&rig, 5), stack, "the stack changed at turn {turn} ({first:?}, {second:?})");
        }
    });
}

/// A superseded act's new folder opens directly under the newer act's
/// front, between the tabs of its group (design review, 2026-12-19): a
/// turn before its first frame doesn't push it to the group's back, and
/// it joins the group where it is.
#[test]
fn a_superseded_acts_folder_drawing_after_a_turn_stays_under_the_front() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_superseded_acts_folder_drawing_after_a_turn_stays_under_the_front", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let papers = tracker.open(&mut rig);
        let notes = tracker.surface();
        let notes_id = tracker.make(&mut rig, notes);
        tick(&mut rig);
        tracker.heard.hold = true;
        let older = tracker.group();
        let source = tracker.surface();
        tracker.add(&older, source, 0);
        let newer = tracker.group();
        tracker.add(&newer, notes, 0);
        newer.done();
        tracker.sync(&mut rig);
        let source_id = tracker.begin(&mut rig, source);
        older.done();
        tracker.sync(&mut rig);
        tick(&mut rig);
        tracker.draw(&mut rig, source);
        tick(&mut rig);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![notes_id, source_id, papers], Some(notes_id)));
        assert_eq!(tabs(&rig, notes_id).len(), 3, "the folder isn't in the group");
    });
}

#[test]
fn new_ungrouped_folders_cascade_from_the_back_of_the_act() {
    isolated("input_handler::touch_input_tests::raise_group_tests::new_ungrouped_folders_cascade_from_the_back_of_the_act", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        let old = tracker.surface();
        let existing = tracker.make(&mut rig, old);
        let start = at(&rig, existing);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (a, gap, b, c) = (tracker.surface(), tracker.surface(), tracker.surface(), tracker.surface());
        for (place, n) in [a, old, gap, b, c].into_iter().enumerate() {
            tracker.add(&act, n, place as u32);
        }
        let [first, _, second, last] = [a, gap, b, c].map(|n| tracker.begin(&mut rig, n));
        tracker.draw(&mut rig, a);
        act.done();
        tracker.sync(&mut rig);
        tracker.close(&mut rig, gap);
        for n in [c, b] {
            tracker.draw(&mut rig, n);
            tick(&mut rig);
        }
        assert_eq!(top(&rig, 4), [first, existing, second, last]);
        let step = |n| start + smithay::utils::Point::from((24 * n, 24 * n));
        assert_eq!(at(&rig, existing), start, "the existing folder stays put");
        assert_eq!([at(&rig, last), at(&rig, second), at(&rig, first)], [step(1), step(2), step(4)], "the folder closed before drawing leaves its step free");
    });
}

#[test]
fn an_all_workspaces_folder_in_front_shows_its_siblings_workspace() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_all_workspaces_folder_in_front_shows_its_siblings_workspace", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        let first = tracker.surface();
        let old = tracker.make(&mut rig, first);
        let display = rig.state.display_of(&window(&rig, old)).unwrap();
        rig.state.set_all_workspaces(&window(&rig, old), true);
        rig.state.settings.tiling.app_workspaces.push(AppWorkspace { app_id: "olo.test.tracker".into(), workspace: 1 });
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        other.open(&mut rig);
        assert_eq!(rig.state.showing(&display), 0);
        tracker.entered(&mut rig);
        tracker.heard.hold = true;
        let act = tracker.group();
        let later = tracker.surface();
        tracker.add(&act, first, 0);
        tracker.add(&act, later, 1);
        let new = tracker.begin(&mut rig, later);
        act.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, later);
        tick(&mut rig);
        assert_eq!(rig.state.showing(&display), 1);
        assert_eq!(top(&rig, 2), [old, new]);
        assert_eq!(focused(&rig), Some(old));
        assert_eq!(tracker.entered(&mut rig), [first]);
    });
}

/// An act's new folders of an app that groups its windows open on one
/// step of the cascade, the first one no other window is on (another
/// app's window counted), and are grouped there, whichever draws first,
/// and whether the act was done before they drew or after.
fn an_acts_new_folders_open_on_one_step(done_first: bool) {
    let mut rig = Rig::start();
    let mut other = Program::connect(&mut rig, "olo.test.other", false);
    let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
    let o = other.open(&mut rig);
    tracker.heard.hold = true;
    let act = tracker.group();
    let (c, b, a) = (tracker.surface(), tracker.surface(), tracker.surface());
    tracker.add(&act, a, 0);
    tracker.add(&act, b, 1);
    tracker.add(&act, c, 2);
    let ids: Vec<u64> = [c, b, a].into_iter().map(|n| tracker.begin(&mut rig, n)).collect();
    if done_first {
        act.done();
        tracker.sync(&mut rig);
    }
    for (i, n) in [a, b, c].into_iter().enumerate() {
        tracker.draw(&mut rig, n);
        tick(&mut rig);
        if i == 0 && !done_first {
            act.done();
            tracker.sync(&mut rig);
        }
    }
    tick(&mut rig);
    let step = at(&rig, o) + smithay::utils::Point::from((24, 24));
    let steps: Vec<_> = ids.iter().map(|&id| at(&rig, id)).collect();
    assert_eq!(steps, vec![step; 3], "the act's folders aren't all on the step after the other app's window");
    let group = window(&rig, ids[0]).decoration().group;
    assert!(group.is_some() && ids.iter().all(|&id| window(&rig, id).decoration().group == group), "the act's folders aren't one group");
}

#[test]
fn an_acts_new_folders_open_on_one_step_done_first() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_acts_new_folders_open_on_one_step_done_first", || an_acts_new_folders_open_on_one_step(true));
}

#[test]
fn an_acts_new_folders_open_on_one_step_done_after() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_acts_new_folders_open_on_one_step_done_after", || an_acts_new_folders_open_on_one_step(false));
}

/// An act's new folders on its app's workspace, which the display isn't
/// showing: on the first step no window there is on (another app's
/// window there counted), not one counted from the workspace shown.
/// A window of a group closed between two turns of upkeep: the window
/// list counts the tabs left from the left at once, not the closed one's
/// as well till the next turn. (A live record taken between the two gave
/// each tab after the closed one a place one too far.)
#[test]
fn the_window_list_counts_no_tab_of_a_window_closed_since_the_last_turn() {
    isolated("input_handler::touch_input_tests::raise_group_tests::the_window_list_counts_no_tab_of_a_window_closed_since_the_last_turn", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", false);
        let [a, b, c] = [notes.surface(), notes.surface(), notes.surface()];
        let ids = [a, b, c].map(|n| notes.make(&mut rig, n));
        tick(&mut rig);
        assert_eq!(tabs(&rig, ids[0]), ids, "the three aren't one group");
        notes.close(&mut rig, b);
        let (Reply::Windows { windows }, _) = rig.ask(&Request::ListWindows) else { panic!("no window list") };
        let listed = |id: u64| windows.iter().find(|w| w.id == id).map(|w| (w.group.is_some(), w.tab));
        assert_eq!([ids[0], ids[2]].map(listed), [Some((true, Some(0))), Some((true, Some(1)))], "the tabs left aren't counted from the left");
    });
}

/// A window shown on its app's workspace and put away with it before a
/// turn of upkeep saw it, then joined there by an act's new windows: it
/// leads their group, which stays where it was, however soon the display
/// left it, and they are in it as the act comes up. (A live run switched
/// away 2 ms after the folder showed, and the act's new folders took it
/// to where they had opened.)
#[test]
fn a_window_put_away_at_once_keeps_its_place_when_an_acts_windows_join_it() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_put_away_at_once_keeps_its_place_when_an_acts_windows_join_it", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let first = tracker.open(&mut rig);
        let display = rig.state.display_of(&window(&rig, first)).unwrap();
        tick(&mut rig);
        rig.state.settings.tiling.app_workspaces.push(AppWorkspace { app_id: "olo.test.tracker".into(), workspace: 1 });
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: Some(display.name()) });
        tick(&mut rig);
        // Shown on workspace 1, and the display back on 0 with no turn
        // between.
        let recipes = tracker.open(&mut rig);
        let place = frame(&rig, recipes);
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: Some(display.name()) });
        tracker.heard.hold = true;
        let act = tracker.group();
        let (books, music) = (tracker.surface(), tracker.surface());
        tracker.add(&act, music, 0);
        tracker.add(&act, books, 1);
        let ids: Vec<u64> = [music, books].into_iter().map(|n| tracker.begin(&mut rig, n)).collect();
        act.done();
        tracker.sync(&mut rig);
        for n in [books, music] {
            tracker.draw(&mut rig, n);
        }
        assert_eq!(rig.state.showing(&display), 1, "the act didn't take the display to its workspace");
        assert_eq!(tabs(&rig, recipes), vec![recipes, ids[0], ids[1]]);
        assert_eq!([recipes, ids[0], ids[1]].map(|id| frame(&rig, id).loc), [place.loc; 3], "the group went to where the act's windows opened");
    });
}

/// An act's new window that goes into its app's group of tabs on the
/// workspace shown is in it from its first content, at the group's
/// frame, while the act waits for its other windows; never shown on a
/// place of its own first (design review, 2026-12-19, FIX 2 point 4).
/// The act then comes up in the group, its front with the keyboard,
/// before a turn of upkeep. So does a new folder of an act superseded,
/// which stays behind.
#[test]
fn an_acts_new_folder_is_in_its_group_from_its_first_content() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_acts_new_folder_is_in_its_group_from_its_first_content", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let recipes_n = tracker.surface();
        let recipes = tracker.make(&mut rig, recipes_n);
        tick(&mut rig);
        let place = frame(&rig, recipes);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (music, books) = (tracker.surface(), tracker.surface());
        tracker.add(&act, music, 0);
        tracker.add(&act, books, 1);
        let [music_id, books_id] = [music, books].map(|n| tracker.begin(&mut rig, n));
        act.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, books);
        assert_eq!((tabs(&rig, recipes), frame(&rig, books_id).loc), (vec![recipes, books_id], place.loc), "the act's folder showed on a place of its own");
        tracker.draw(&mut rig, music);
        assert_eq!(tabs(&rig, recipes), vec![recipes, music_id, books_id]);
        assert_eq!([music_id, books_id].map(|id| frame(&rig, id).loc), [place.loc; 2], "the act's folder showed on a place of its own");
        assert_eq!((top(&rig, 1), focused(&rig)), (vec![music_id], Some(music_id)));

        let (earlier, later) = (tracker.group(), tracker.group());
        tracker.add(&later, recipes_n, 0);
        later.done();
        tracker.sync(&mut rig);
        let late = tracker.surface();
        tracker.add(&earlier, late, 0);
        let late_id = tracker.begin(&mut rig, late);
        tracker.draw(&mut rig, late);
        assert!(tabs(&rig, recipes).contains(&late_id), "the superseded act's folder isn't in its group");
        assert_eq!(frame(&rig, late_id).loc, place.loc, "the superseded act's folder showed on a place of its own");
        assert_eq!((top(&rig, 1), focused(&rig)), (vec![recipes], Some(recipes)), "the superseded act's folder came in front");
    });
}

/// A folder of an act, minimized out of its group on its app's
/// workspace, the display on another, with an alert of the act over it:
/// as the act comes up, the display goes there, the folder is back in
/// its group at the group's frame, and its alert is over it there,
/// before anything is drawn or listed. (A live run listed it first on
/// the place it had before it joined the group, its alert over that,
/// till the next turn of upkeep.)
#[test]
fn an_acts_folder_brought_back_from_minimized_is_in_its_group_as_it_comes_up() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_acts_folder_brought_back_from_minimized_is_in_its_group_as_it_comes_up", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let first = tracker.open(&mut rig);
        let display = rig.state.display_of(&window(&rig, first)).unwrap();
        rig.state.settings.tiling.app_workspaces.push(AppWorkspace { app_id: "olo.test.tracker".into(), workspace: 1 });
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: Some(display.name()) });
        tick(&mut rig);
        let recipes = tracker.open(&mut rig);
        tick(&mut rig);
        let docs = tracker.surface();
        let docs_id = tracker.make(&mut rig, docs);
        tick(&mut rig);
        let place = frame(&rig, recipes);
        assert_eq!((tabs(&rig, recipes), frame(&rig, docs_id).loc), (vec![recipes, docs_id], place.loc), "the folder didn't join its group");
        rig.request_ok(Request::Minimize { id: docs_id });
        tick(&mut rig);
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: Some(display.name()) });
        tick(&mut rig);
        tracker.heard.hold = true;
        let act = tracker.group();
        let alert = tracker.surface();
        tracker.add(&act, alert, 0);
        tracker.add(&act, docs, 1);
        let alert_id = tracker.begin_alert(&mut rig, alert, Some(docs));
        act.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, alert);
        assert_eq!(rig.state.showing(&display), 1, "the act didn't take the display to its workspace");
        assert_eq!((tabs(&rig, recipes), frame(&rig, docs_id).loc), (vec![recipes, docs_id], place.loc), "the folder came back on a place of its own");
        let over = crate::layout::over_parent(frame(&rig, docs_id), frame(&rig, alert_id).size);
        assert_eq!(frame(&rig, alert_id).loc, over, "the alert isn't over its folder in the group");
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![alert_id, docs_id], Some(alert_id)));
    });
}

/// An act of one window, then an act of an alert over it, asked for at
/// once (Tracker's folder with a missing file's alert): the keyboard
/// goes to the window as its act comes up, then to the alert as its act
/// does, once each. (Each took it as it was made too, the alert while it
/// waited, out of sight, for its window.)
#[test]
fn a_window_and_an_alert_over_it_in_acts_of_their_own_take_the_keyboard_once_each() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_and_an_alert_over_it_in_acts_of_their_own_take_the_keyboard_once_each", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let other_id = other.open(&mut rig);
        tracker.entered(&mut rig);
        tracker.heard.hold = true;
        let (folder_act, alert_act) = (tracker.group(), tracker.group());
        let (folder, alert) = (tracker.surface(), tracker.surface());
        tracker.add(&folder_act, folder, 0);
        let folder_id = tracker.begin(&mut rig, folder);
        folder_act.done();
        tracker.add(&alert_act, alert, 0);
        let alert_id = tracker.begin_alert(&mut rig, alert, Some(folder));
        alert_act.done();
        tracker.sync(&mut rig);
        assert_eq!(focused(&rig), Some(other_id), "a window of an act not up took the keyboard as it was made");
        tracker.draw(&mut rig, alert);
        tracker.draw(&mut rig, folder);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![alert_id, folder_id, other_id], Some(alert_id)));
        assert_eq!(tracker.entered(&mut rig), vec![folder, alert], "the keyboard went to a window its act didn't give it to");
    });
}

/// Two alerts naming no window, in an act of their own, made bottom
/// first as the kit opens them (Tracker's request for two paths with
/// nothing there): the top one comes up in front with the keyboard, the
/// other never having had it, and Return on it hands the keyboard down
/// to the other.
#[test]
fn two_alerts_alone_in_an_act_give_the_keyboard_to_the_top_one() {
    isolated("input_handler::touch_input_tests::raise_group_tests::two_alerts_alone_in_an_act_give_the_keyboard_to_the_top_one", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let other_id = other.open(&mut rig);
        tracker.entered(&mut rig);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (lower, upper) = (tracker.surface(), tracker.surface());
        tracker.add(&act, upper, 0);
        tracker.add(&act, lower, 1);
        let lower_id = tracker.begin_alert(&mut rig, lower, None);
        let upper_id = tracker.begin_alert(&mut rig, upper, Some(lower));
        act.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, upper);
        tracker.draw(&mut rig, lower);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![upper_id, lower_id, other_id], Some(upper_id)));
        assert_eq!(tracker.entered(&mut rig), vec![upper], "the lower alert had the keyboard on the way");
        tracker.close(&mut rig, upper);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![lower_id, other_id], Some(lower_id)));
        assert_eq!(tracker.entered(&mut rig), vec![lower]);
    });
}

#[test]
fn an_acts_new_folders_on_their_apps_workspace_count_the_windows_there() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_acts_new_folders_on_their_apps_workspace_count_the_windows_there", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        // Another app's window on workspace 1, then the display back on 0
        // with windows on two steps there.
        let there = other.open(&mut rig);
        let display = rig.state.display_of(&window(&rig, there)).unwrap();
        let there_at = at(&rig, there);
        rig.request_ok(Request::MoveToWorkspace { id: there, index: 1, output: None });
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: Some(display.name()) });
        other.open(&mut rig);
        other.open(&mut rig);
        rig.state.settings.tiling.app_workspaces.push(AppWorkspace { app_id: "olo.test.tracker".into(), workspace: 1 });
        tracker.heard.hold = true;
        let act = tracker.group();
        let (b, a) = (tracker.surface(), tracker.surface());
        tracker.add(&act, a, 0);
        tracker.add(&act, b, 1);
        let ids: Vec<u64> = [b, a].into_iter().map(|n| tracker.begin(&mut rig, n)).collect();
        for n in [a, b] {
            tracker.draw(&mut rig, n);
            tick(&mut rig);
        }
        act.done();
        tracker.sync(&mut rig);
        tick(&mut rig);
        assert_eq!(rig.state.showing(&display), 1, "the act didn't take the display to its workspace");
        let step = there_at + smithay::utils::Point::from((24, 24));
        assert_eq!(ids.iter().map(|&id| at(&rig, id)).collect::<Vec<_>>(), vec![step; 2]);
    });
}

/// An act's new folders joining their app's group one turn after
/// another take their tabs in the act's order, after the tab already
/// there, whatever order they were made in; a tab the person moves
/// stays where it was put.
#[test]
fn an_acts_new_folders_take_their_tabs_in_its_order() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_acts_new_folders_take_their_tabs_in_its_order", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let x = tracker.open(&mut rig);
        tracker.heard.hold = true;
        let act = tracker.group();
        let (c, b, a) = (tracker.surface(), tracker.surface(), tracker.surface());
        tracker.add(&act, a, 0);
        tracker.add(&act, b, 1);
        tracker.add(&act, c, 2);
        let made: Vec<u64> = [c, b, a].into_iter().map(|n| tracker.begin(&mut rig, n)).collect();
        let (c_id, b_id, a_id) = (made[0], made[1], made[2]);
        act.done();
        tracker.sync(&mut rig);
        for n in [c, b, a] {
            tracker.draw(&mut rig, n);
            tick(&mut rig);
        }
        assert_eq!(tabs(&rig, x), vec![x, a_id, b_id, c_id]);
        rig.request_ok(Request::GroupWindow { id: c_id, with: x, index: Some(1) });
        tick(&mut rig);
        tick(&mut rig);
        assert_eq!(tabs(&rig, x), vec![x, c_id, a_id, b_id], "the tab moved by hand went back");
    });
}

#[test]
fn a_new_window_after_reload_cannot_take_the_closed_twins_place() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::a_new_window_after_reload_cannot_take_the_closed_twins_place",
        &[("WAYLAND_DISPLAY", "wayland-twins")],
        || {
            let mut rig = Rig::start();
            let connect = |rig: &mut Rig| Program::connect(rig, "olo.test.notes", true);
            let mut app = connect(&mut rig);
            let old = app.open(&mut rig);
            let closed = (43, 58).into();
            rig.state.space.relocate_element(&window(&rig, old), closed);
            app.close(&mut rig, 0);
            let open = app.open(&mut rig);
            app.windows[&1].1.set_title("olo.test.notes 0".into());
            app.sync(&mut rig);
            let live = (122, 96).into();
            rig.state.space.relocate_element(&window(&rig, open), live);
            rig.state.save_layout();
            app.quit(&mut rig);
            rig.state.layout = crate::layout::load();

            let mut app = connect(&mut rig);
            let back = app.open(&mut rig);
            assert_eq!(frame(&rig, back).loc, live);
            let new = app.open(&mut rig);
            let fresh = frame(&rig, new).loc;
            assert_ne!(fresh, closed, "the new window took a place its app had closed before reload");

            app.quit(&mut rig);
            let mut app = connect(&mut rig);
            let back = app.open(&mut rig);
            let new = app.open(&mut rig);
            assert_eq!((frame(&rig, back).loc, frame(&rig, new).loc), (live, fresh));
        },
    );
}

/// A window coming back after app_server restarted keeps its tab's place
/// before an act's new folder made while it was on its way back.
#[test]
fn a_window_coming_back_keeps_its_tab_before_an_acts_new_folder() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::a_window_coming_back_keeps_its_tab_before_an_acts_new_folder",
        &[("WAYLAND_DISPLAY", "wayland-raise")],
        || {
            let mut rig = Rig::start();
            let mut before = Program::connect(&mut rig, "olo.test.tracker", true);
            let x = before.surface();
            let x_id = before.make(&mut rig, x);
            // (A tab place past any given out here so far.)
            window(&rig, x_id).meta().tab_order.set(1 << 40);
            rig.state.save_layout();
            before.quit(&mut rig);
            rig.state.layout = crate::layout::load();
            assert!(!rig.state.layout.is_empty(), "the window's place wasn't saved");
            let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
            let (x, a) = (tracker.surface(), tracker.surface());
            // The act made, then the window coming back put back, then the
            // act's new folder. (Made first, the new folder would take the
            // window's place: a returning window's title may change.)
            let act = tracker.group();
            tracker.sync(&mut rig);
            let x_id = tracker.make(&mut rig, x);
            tracker.add(&act, a, 0);
            let a_id = tracker.make(&mut rig, a);
            act.done();
            tracker.sync(&mut rig);
            tick(&mut rig);
            assert_eq!(tabs(&rig, x_id), vec![x_id, a_id]);
        },
    );
}

/// A superseded act's alert placed directly over its folder, behind the
/// newer act's window, in Focus or in auto-tiling (the folder a tab of
/// the front tile's group): it stays behind turn after turn, till its
/// folder is given the keyboard, then comes up over it. In Focus, an
/// alert of a superseded act naming no window stays behind too.
fn a_superseded_acts_alert_stays_behind(mode: WindowingMode) {
    let mut rig = Rig::start();
    let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
    let (folder, new, late) = (tracker.surface(), tracker.surface(), tracker.surface());
    let folder_id = tracker.make(&mut rig, folder);
    let display = rig.state.display_of(&window(&rig, folder_id)).unwrap();
    rig.ask(&Request::SetWindowingMode { mode, workspace: None, output: Some(display.name()) });
    tick(&mut rig);
    tracker.heard.hold = true;
    let older = tracker.group();
    tracker.add(&older, folder, 1);
    let newer = tracker.group();
    tracker.add(&newer, new, 0);
    let new_id = tracker.begin(&mut rig, new);
    newer.done();
    tracker.sync(&mut rig);
    tracker.draw(&mut rig, new);
    tracker.add(&older, late, 0);
    let late_id = tracker.begin_alert(&mut rig, late, Some(folder));
    older.done();
    tracker.draw(&mut rig, late);
    for _ in 0..3 {
        tick(&mut rig);
    }
    record(&mut rig, &format!("A1 in {mode:?}, the superseded alert behind"));
    assert_eq!((front(&rig)[0], focused(&rig)), (new_id, Some(new_id)), "the superseded alert came over the newer act's window");
    if mode == WindowingMode::Focus {
        // Point 7: its folder gone before it opened.
        let older = tracker.group();
        let (gone, alone) = (tracker.surface(), tracker.surface());
        tracker.add(&older, gone, 1);
        tracker.begin(&mut rig, gone);
        let newer = tracker.group();
        tracker.add(&newer, new, 0);
        newer.done();
        tracker.sync(&mut rig);
        tracker.close(&mut rig, gone);
        tracker.add(&older, alone, 0);
        tracker.begin_alert(&mut rig, alone, None);
        older.done();
        tracker.draw(&mut rig, alone);
        for _ in 0..3 {
            tick(&mut rig);
        }
        record(&mut rig, "point 7 in Focus");
        assert_eq!((front(&rig)[0], focused(&rig)), (new_id, Some(new_id)), "the alert naming no window came over the newer act's window");
    }
    // (Activated, a window with an alert open over it takes the keyboard
    // itself, whatever act the alert was in: the record says which has
    // it.)
    rig.request_ok(Request::Activate { id: folder_id });
    tick(&mut rig);
    record(&mut rig, &format!("A1 in {mode:?}, the folder activated"));
    assert_eq!(top(&rig, 2), vec![late_id, folder_id], "the alert didn't come up over its folder");
}

#[test]
fn a_superseded_acts_alert_stays_behind_in_focus() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_superseded_acts_alert_stays_behind_in_focus", || a_superseded_acts_alert_stays_behind(WindowingMode::Focus));
}

#[test]
fn a_superseded_acts_alert_stays_behind_in_auto_tiling() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_superseded_acts_alert_stays_behind_in_auto_tiling", || a_superseded_acts_alert_stays_behind(WindowingMode::AutoTiling));
}

/// Records for design review: an act's alert placed behind because a
/// newer act superseded it, then its folder activated, and the newer
/// act's window closed. The stack and the keyboard at each.
#[test]
fn records_of_a_superseded_acts_alert_after_its_folder_and_the_front_close() {
    isolated("input_handler::touch_input_tests::raise_group_tests::records_of_a_superseded_acts_alert_after_its_folder_and_the_front_close", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        let (folder, new, late) = (tracker.surface(), tracker.surface(), tracker.surface());
        let folder_id = tracker.make(&mut rig, folder);
        tracker.heard.hold = true;
        let older = tracker.group();
        tracker.add(&older, folder, 1);
        let newer = tracker.group();
        tracker.add(&newer, new, 0);
        let new_id = tracker.begin(&mut rig, new);
        newer.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, new);
        tracker.add(&older, late, 0);
        let late_id = tracker.begin_alert(&mut rig, late, Some(folder));
        older.done();
        tracker.draw(&mut rig, late);
        tick(&mut rig);
        record(&mut rig, "A1 superseded");
        assert_eq!(top(&rig, 3), vec![new_id, late_id, folder_id]);
        tracker.close(&mut rig, new);
        tick(&mut rig);
        record(&mut rig, "A1, the newer front closed");
        // (What the person must see then: the alert in front of its
        // folder, with the keyboard.)
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![late_id, folder_id], Some(late_id)), "the alert isn't in front of its folder with the keyboard");
        rig.request_ok(Request::Activate { id: folder_id });
        tick(&mut rig);
        record(&mut rig, "A1, the folder activated");
        assert_eq!(top(&rig, 2), vec![late_id, folder_id], "the alert isn't over its folder");
    });
}

/// A dialog drawn before its window, held for it, comes up where it
/// would have had it shown as it drew (design review, 2026-12-19,
/// finding 7): with the keyboard if no other window took it meanwhile,
/// else directly over its window under the one that took it, which
/// keeps the keyboard; its window gone, in the middle of the display,
/// the same way. Two held for one window come up in the order they
/// drew, the later over the earlier with the keyboard.
#[test]
fn a_dialog_held_for_its_window_comes_up_where_it_would_have_as_it_drew() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_dialog_held_for_its_window_comes_up_where_it_would_have_as_it_drew", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", true);
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        rig.state.settings.tiling.ungrouped_apps.extend(["olo.test.notes".into(), "olo.test.other".into()]);
        notes.heard.hold = true;
        let place = |rig: &Rig, id: u64| front(rig).iter().position(|&w| w == id).expect("on screen");
        // Another window opened meanwhile.
        let (folder, dialog) = (notes.surface(), notes.surface());
        let folder_id = notes.begin(&mut rig, folder);
        let dialog_id = notes.begin_child(&mut rig, dialog, Some(folder));
        notes.draw(&mut rig, dialog);
        let other_id = other.open(&mut rig);
        notes.draw(&mut rig, folder);
        tick(&mut rig);
        tick(&mut rig);
        assert_eq!((front(&rig)[0], focused(&rig), active(&rig, other_id)), (other_id, Some(other_id), true), "the window opened meanwhile lost the keyboard");
        assert_eq!(place(&rig, dialog_id) + 1, place(&rig, folder_id), "the dialog isn't directly over its window");
        assert_eq!(frame(&rig, dialog_id).loc, crate::layout::over_parent(frame(&rig, folder_id), frame(&rig, dialog_id).size));
        // Its window gone before it drew, another opened meanwhile.
        let (gone, gone_dialog) = (notes.surface(), notes.surface());
        notes.begin(&mut rig, gone);
        let gone_dialog_id = notes.begin_child(&mut rig, gone_dialog, Some(gone));
        notes.draw(&mut rig, gone_dialog);
        let other_too = other.open(&mut rig);
        notes.close(&mut rig, gone);
        tick(&mut rig);
        assert_eq!((top(&rig, 2), focused(&rig)), (vec![other_too, gone_dialog_id], Some(other_too)), "its window gone, the dialog isn't directly under the window with the keyboard");
        // Its window gone, the keyboard where it was.
        let (alone, alone_dialog) = (notes.surface(), notes.surface());
        notes.begin(&mut rig, alone);
        let alone_dialog_id = notes.begin_child(&mut rig, alone_dialog, Some(alone));
        notes.draw(&mut rig, alone_dialog);
        notes.close(&mut rig, alone);
        tick(&mut rig);
        assert_eq!((front(&rig)[0], focused(&rig)), (alone_dialog_id, Some(alone_dialog_id)), "its window gone, the dialog didn't come up with the keyboard");
        // Let go of by its window, still there (`set_parent(None)`): as one
        // whose window went, in the middle of the display, under another
        // window given the keyboard meanwhile, or in front with it if it
        // stayed (code review, 2026-12-19, FIX 4's finding 7).
        let in_middle = |rig: &Rig, id: u64| {
            let at = frame(rig, id);
            let output = rig.state.space.output_under(rig.state.pointer.current_location()).next().cloned().unwrap();
            let (screen, usable) = (rig.state.space.output_geometry(&output).unwrap(), rig.state.usable_area(&output).unwrap());
            let x = (screen.loc.x + (screen.size.w - at.size.w) / 2).min(usable.loc.x + usable.size.w - at.size.w).max(usable.loc.x);
            let y = (screen.loc.y + (screen.size.h - at.size.h) / 2).min(usable.loc.y + usable.size.h - at.size.h).max(usable.loc.y);
            at.loc == (x, y).into()
        };
        for other_takes in [true, false] {
            let (keeps, let_go) = (notes.surface(), notes.surface());
            notes.begin(&mut rig, keeps);
            let let_go_id = notes.begin_child(&mut rig, let_go, Some(keeps));
            notes.draw(&mut rig, let_go);
            let other_id = other_takes.then(|| other.open(&mut rig));
            notes.reparent(&mut rig, let_go, None);
            tick(&mut rig);
            match other_id {
                Some(other_id) => assert_eq!((top(&rig, 2), focused(&rig)), (vec![other_id, let_go_id], Some(other_id)), "let go of, the dialog isn't directly under the window with the keyboard"),
                None => assert_eq!((front(&rig)[0], focused(&rig)), (let_go_id, Some(let_go_id)), "let go of, the dialog didn't come up with the keyboard"),
            }
            assert!(in_middle(&rig, let_go_id), "let go of, the dialog isn't in the middle of the display");
        }
        // Two held for one window.
        let (two, first, second) = (notes.surface(), notes.surface(), notes.surface());
        let two_id = notes.begin(&mut rig, two);
        let first_id = notes.begin_child(&mut rig, first, Some(two));
        let second_id = notes.begin_child(&mut rig, second, Some(two));
        notes.draw(&mut rig, first);
        notes.draw(&mut rig, second);
        notes.draw(&mut rig, two);
        tick(&mut rig);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![second_id, first_id, two_id], Some(second_id)), "two dialogs held for one window");
    });
}

/// A window an act waits for, through a window of the act held for it,
/// is told it isn't out of sight, so it draws and the act comes up,
/// though it was minimized before it drew: the act's window named before
/// it was held or after, and with a held window between them (design
/// review, 2026-12-19, finding 8).
#[test]
fn a_window_an_acts_held_window_waits_for_is_told_it_is_in_sight() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_an_acts_held_window_waits_for_is_told_it_is_in_sight", || {
        let mut rig = Rig::start();
        for (app_id, named_first, between) in [("olo.test.first", true, false), ("olo.test.after", false, false), ("olo.test.between", true, true)] {
            let mut tracker = Program::connect(&mut rig, app_id, true);
            rig.state.settings.tiling.ungrouped_apps.push(app_id.into());
            tracker.heard.hold = true;
            let suspended = |tracker: &mut Program, rig: &mut Rig, n: usize| {
                tracker.sync(rig);
                tick(rig);
                tracker.sync(rig);
                tracker.heard.suspended.contains(&tracker.heard.surfaces[n])
            };
            let (top_n, mid, alert) = (tracker.surface(), tracker.surface(), tracker.surface());
            let top_id = tracker.begin(&mut rig, top_n);
            rig.request_ok(Request::Minimize { id: top_id });
            assert!(suspended(&mut tracker, &mut rig, top_n), "{app_id}: minimized before it drew, it wasn't told it is out of sight");
            let parent = if between {
                tracker.begin_child(&mut rig, mid, Some(top_n));
                tracker.draw(&mut rig, mid);
                mid
            } else {
                top_n
            };
            let act = tracker.group();
            if named_first {
                tracker.add(&act, alert, 0);
            }
            let alert_id = tracker.begin_alert(&mut rig, alert, Some(parent));
            tracker.draw(&mut rig, alert);
            if !named_first {
                assert!(suspended(&mut tracker, &mut rig, top_n), "{app_id}: held, in no act, its window was told it is in sight");
                tracker.add(&act, alert, 0);
            }
            act.done();
            assert!(!suspended(&mut tracker, &mut rig, top_n), "{app_id}: the window the act waits for is still told it is out of sight");
            tracker.draw(&mut rig, top_n);
            tick(&mut rig);
            assert_eq!((front(&rig)[0], focused(&rig)), (alert_id, Some(alert_id)), "{app_id}: the act didn't come up");
        }
    });
}

/// A superseded act's window not drawn yet, made behind the front,
/// is passed over when the front closes: the keyboard goes to the
/// window under it that shows (code review, 2026-12-19, finding 9).
#[test]
fn the_keyboard_passes_over_a_superseded_acts_window_not_drawn_yet() {
    isolated("input_handler::touch_input_tests::raise_group_tests::the_keyboard_passes_over_a_superseded_acts_window_not_drawn_yet", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        rig.state.settings.tiling.ungrouped_apps.push("olo.test.tracker".into());
        let other_id = other.open(&mut rig);
        tracker.heard.hold = true;
        let (older, newer) = (tracker.group(), tracker.group());
        let (notes, late) = (tracker.surface(), tracker.surface());
        tracker.add(&newer, notes, 0);
        let notes_id = tracker.begin(&mut rig, notes);
        newer.done();
        tracker.sync(&mut rig);
        tracker.draw(&mut rig, notes);
        tick(&mut rig);
        assert_eq!(focused(&rig), Some(notes_id), "the newer act's window hasn't the keyboard");
        tracker.add(&older, late, 0);
        let late_id = tracker.begin(&mut rig, late);
        older.done();
        tracker.sync(&mut rig);
        tick(&mut rig);
        tracker.close(&mut rig, notes);
        tick(&mut rig);
        assert_eq!(focused(&rig), Some(other_id), "the keyboard went to the superseded act's window {late_id}, which shows nothing");
    });
}

/// A superseded act's new folders take their tabs in its order after
/// the tab already there, whichever was made first, and the tab with
/// the keyboard keeps it (design review, 2026-12-19, finding 10).
fn a_superseded_acts_new_folders_take_their_tabs_in_its_order(a_first: bool) {
    let mut rig = Rig::start();
    let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
    let x = tracker.surface();
    let x_id = tracker.make(&mut rig, x);
    tick(&mut rig);
    tracker.heard.hold = true;
    let (earlier, later) = (tracker.group(), tracker.group());
    tracker.add(&later, x, 0);
    later.done();
    tracker.sync(&mut rig);
    let (a, b) = (tracker.surface(), tracker.surface());
    tracker.add(&earlier, a, 0);
    tracker.add(&earlier, b, 1);
    let order = if a_first { [a, b] } else { [b, a] };
    let made = order.map(|n| tracker.begin(&mut rig, n));
    let (a_id, b_id) = if a_first { (made[0], made[1]) } else { (made[1], made[0]) };
    earlier.done();
    tracker.sync(&mut rig);
    for n in order {
        tracker.draw(&mut rig, n);
        tick(&mut rig);
    }
    record(&mut rig, if a_first { "superseded tabs, A made first" } else { "superseded tabs, B made first" });
    assert_eq!((tabs(&rig, x_id), focused(&rig)), (vec![x_id, a_id, b_id], Some(x_id)));
}

#[test]
fn a_superseded_acts_new_folders_take_their_tabs_in_its_order_a_first() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_superseded_acts_new_folders_take_their_tabs_in_its_order_a_first", || {
        a_superseded_acts_new_folders_take_their_tabs_in_its_order(true)
    });
}

#[test]
fn a_superseded_acts_new_folders_take_their_tabs_in_its_order_b_first() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_superseded_acts_new_folders_take_their_tabs_in_its_order_b_first", || {
        a_superseded_acts_new_folders_take_their_tabs_in_its_order(false)
    });
}

#[test]
fn a_pq_surface_keeps_its_buffer_off_the_scanout_plane() {
    use smithay::backend::renderer::{
        ColorSource, SurfaceColor,
        element::{
            Kind, RenderElement,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
        pixman::PixmanRenderer,
    };

    isolated("input_handler::touch_input_tests::raise_group_tests::a_pq_surface_keeps_its_buffer_off_the_scanout_plane", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.movie", true);
        let id = app.open(&mut rig);
        let surface = window(&rig, id).wl_surface().unwrap().into_owned();
        let mut renderer = PixmanRenderer::new().unwrap();
        let mut can_scan_out = || {
            let elements: Vec<WaylandSurfaceRenderElement<_>> = render_elements_from_surface_tree(&mut renderer, &surface, (0, 0), 1.0, 1.0, Kind::ScanoutCandidate);
            elements[0].underlying_storage(&mut renderer).is_some()
        };
        assert!(can_scan_out());
        let pq = ColorSource { primaries: olo_color::Primaries::BT2020, transfer: olo_color::Transfer::Pq };
        for description in [Some(pq), None] {
            smithay::wayland::compositor::with_states(&surface, |s| s.cached_state.get::<SurfaceColor>().pending().0 = description);
            app.heard.surfaces[0].commit();
            app.sync(&mut rig);
            assert_eq!(can_scan_out(), description.is_none(), "the plane would skip colour conversion");
        }
    });
}

#[test]
fn a_parent_moves_the_subsurface_without_committing_its_pending_buffer() {
    use smithay::backend::renderer::{
        element::{
            Element, Kind,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
        pixman::PixmanRenderer,
    };

    isolated("input_handler::touch_input_tests::raise_group_tests::a_parent_moves_the_subsurface_without_committing_its_pending_buffer", || {
        let mut rig = Rig::start();
        let mut app = Program::connect(&mut rig, "olo.test.movie", true);
        let id = app.open(&mut rig);
        let surface = window(&rig, id).wl_surface().unwrap().into_owned();
        let qh = app.queue.handle();
        let parent = app.heard.surfaces[0].clone();
        let child = app.heard.compositor.as_ref().unwrap().create_surface(&qh, ());
        let sub = app.heard.subcompositor.as_ref().unwrap().get_subsurface(&child, &parent, &qh, ());
        let mut renderer = PixmanRenderer::new().unwrap();
        let mut commit_parent = |app: &mut Program| {
            parent.commit();
            app.sync(&mut rig);
            let elements: Vec<WaylandSurfaceRenderElement<_>> = render_elements_from_surface_tree(&mut renderer, &surface, (0, 0), 1.0, 1.0, Kind::Unspecified);
            elements.iter().map(|e| e.geometry(1.0.into())).find(|g| g.loc.x != 0)
        };
        app.heard.paint(&child, &qh);
        sub.set_position(15, 20);
        child.set_buffer_scale(2);
        let shown = commit_parent(&mut app).unwrap();
        assert_eq!(shown.size, (WIDTH / 2, HEIGHT / 2).into(), "the child never committed the new scale");
        child.attach(None, 0, 0);
        sub.set_position(37, 43);
        assert_eq!(commit_parent(&mut app).unwrap().loc, (37, 43).into());
        child.commit();
        assert!(commit_parent(&mut app).is_none());
    });
}

/// A dialog held for its window, made larger by a subsurface drawing on
/// its own (desynchronized) with no commit of the dialog after: placed
/// at that size over its window (code review, 2026-12-19, finding 15).
#[test]
fn a_held_dialog_made_larger_by_its_subsurface_is_placed_at_that_size() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_held_dialog_made_larger_by_its_subsurface_is_placed_at_that_size", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", true);
        notes.heard.hold = true;
        let (folder, dialog, part) = (notes.surface(), notes.surface(), notes.surface());
        let folder_id = notes.begin(&mut rig, folder);
        let dialog_id = notes.begin_child(&mut rig, dialog, Some(folder));
        let qh = notes.queue.handle();
        let sub = notes.heard.subcompositor.as_ref().unwrap().get_subsurface(&notes.heard.surfaces[part], &notes.heard.surfaces[dialog], &qh, ());
        sub.set_position(WIDTH / 4, HEIGHT / 4);
        sub.set_desync();
        notes.draw(&mut rig, dialog);
        notes.heard.paint(&notes.heard.surfaces[part], &qh);
        notes.sync(&mut rig);
        notes.draw(&mut rig, folder);
        tick(&mut rig);
        let dialog_frame = frame(&rig, dialog_id);
        assert_eq!(dialog_frame.size, window(&rig, dialog_id).outer_size((WIDTH * 3 / 4, HEIGHT * 3 / 4).into()), "the dialog wasn't placed at the size its subsurface made it");
        // (Over its window at that size, wider than it: kept on the
        // display.)
        let over = crate::layout::over_parent(frame(&rig, folder_id), dialog_frame.size);
        assert_eq!(dialog_frame.loc, (over.x.max(0), over.y).into());
    });
}

/// A window come to the front of its group before it has drawn at the
/// group's size shows only its tab, the window that was in front still
/// drawn, till it draws at that size; a commit at another size changes
/// nothing, and once 100 ms have passed from when it came forward it
/// shows anyway (design review, 2026-12-19, finding 16).
#[test]
fn a_tab_come_forward_shows_once_drawn_at_its_groups_size() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_tab_come_forward_shows_once_drawn_at_its_groups_size", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", false);
        // (Larger than the new windows, which draw at half the panel.)
        let x_n = notes.surface();
        notes.heard.sizes.push((notes.heard.surfaces[x_n].clone(), (WIDTH * 3 / 4, HEIGHT * 3 / 4)));
        let x = notes.make(&mut rig, x_n);
        tick(&mut rig);
        notes.heard.hold = true;
        let t0 = Instant::now();
        let at = |rig: &mut Rig, ms: u64| {
            crate::shell::groups::hold_time(Some(t0 + Duration::from_millis(ms)));
            tick(rig);
        };
        let shows = |rig: &Rig, id: u64| !window(rig, id).tab_only();
        // (Drawn without first hearing what it was last asked: a commit
        // at the size it had.)
        let commit_unasked = |notes: &mut Program, rig: &mut Rig, n: usize| {
            notes.heard.paint(&notes.heard.surfaces[n], &notes.queue.handle());
            notes.sync(rig);
        };
        // Drawn at its group's size.
        crate::shell::groups::hold_time(Some(t0));
        let n = notes.surface();
        let n_id = notes.begin(&mut rig, n);
        notes.draw(&mut rig, n);
        assert!(listed(&mut rig, n_id).settling, "the first size was reported ready before joining the group");
        at(&mut rig, 0);
        assert_eq!(tabs(&rig, x), vec![x, n_id], "the new window didn't join its group");
        assert_eq!((shows(&rig, x), shows(&rig, n_id)), (true, false), "joined, the new tab showed before it drew at its group's size");
        rig.state.open_overview();
        let visible: Vec<_> = rig.state.overview_info().windows.iter().map(|w| w.id).collect();
        rig.state.overview_interrupted();
        assert_eq!(visible, vec![x], "Overview should show the page still on screen");
        commit_unasked(&mut notes, &mut rig, n);
        at(&mut rig, 16);
        assert_eq!((shows(&rig, x), shows(&rig, n_id)), (true, false), "the new tab showed after a commit at another size");
        // (Its group's size heard and acknowledged, then drawn at its own:
        // what it drew is another size all the same, code review,
        // 2026-12-19, FIX 3's finding 2.)
        notes.draw(&mut rig, n);
        at(&mut rig, 32);
        assert_eq!((shows(&rig, x), shows(&rig, n_id)), (true, false), "the new tab showed, drawn at another size than the one it acknowledged");
        assert!(listed(&mut rig, n_id).settling, "the new tab said it was ready for a click while the old document still showed");
        notes.heard.sizes.push((notes.heard.surfaces[n].clone(), (WIDTH * 3 / 4, HEIGHT * 3 / 4)));
        notes.draw(&mut rig, n);
        at(&mut rig, 48);
        assert_eq!((shows(&rig, x), shows(&rig, n_id)), (false, true), "drawn at its group's size, the new tab doesn't show");
        assert!(!listed(&mut rig, n_id).settling, "the group size is still reported pending after it was drawn");
        assert_eq!((front(&rig)[0], frame(&rig, n_id)), (n_id, frame(&rig, x)), "the new tab isn't in front in its group's frame");
        // Never drawn at its group's size.
        crate::shell::groups::hold_time(Some(t0 + Duration::from_millis(1000)));
        let m = notes.surface();
        let m_id = notes.begin(&mut rig, m);
        notes.draw(&mut rig, m);
        at(&mut rig, 1000);
        assert_eq!((shows(&rig, n_id), shows(&rig, m_id)), (true, false), "joined, the new tab showed before it drew at its group's size");
        commit_unasked(&mut notes, &mut rig, m);
        at(&mut rig, 1050);
        assert_eq!((shows(&rig, n_id), shows(&rig, m_id)), (true, false), "a commit at another size at 50 ms showed the new tab");
        at(&mut rig, 1099);
        assert!(!shows(&rig, m_id), "the new tab showed before 100 ms");
        at(&mut rig, 1100);
        assert_eq!((shows(&rig, n_id), shows(&rig, m_id)), (false, true), "at 100 ms the new tab doesn't show");
        crate::shell::groups::hold_time(None);
    });
}

/// While a window come to the front of its group waits to show, the
/// group's frame keeps showing the window it showed as the wait began:
/// an act stacking a new window A over B, a tab behind, over X, the
/// front, shows X, then A, never B; with X closed meanwhile, B, the next
/// that can show (design review, 2026-12-19, FIX 3's finding 3).
fn a_group_keeps_showing_its_front_while_a_tab_come_forward_waits(close_x: bool) {
    let mut rig = Rig::start();
    let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
    let big = (WIDTH * 3 / 4, HEIGHT * 3 / 4);
    let t0 = Instant::now();
    let at = |rig: &mut Rig, ms: u64| {
        crate::shell::groups::hold_time(Some(t0 + Duration::from_millis(ms)));
        tick(rig);
    };
    let shows = |rig: &Rig, id: u64| !window(rig, id).tab_only();
    let (x, b, a) = (tracker.surface(), tracker.surface(), tracker.surface());
    for n in [x, b] {
        tracker.heard.sizes.push((tracker.heard.surfaces[n].clone(), big));
    }
    let x_id = tracker.make(&mut rig, x);
    at(&mut rig, 0);
    let b_id = tracker.make(&mut rig, b);
    at(&mut rig, 1000);
    rig.request_ok(Request::Activate { id: x_id });
    at(&mut rig, 2000);
    assert_eq!((tabs(&rig, x_id), shows(&rig, x_id), shows(&rig, b_id)), (vec![x_id, b_id], true, false), "X isn't its group's front with B a tab behind");
    tracker.heard.hold = true;
    let act = tracker.group();
    tracker.add(&act, a, 0);
    tracker.add(&act, b, 1);
    let a_id = tracker.begin(&mut rig, a);
    act.done();
    tracker.sync(&mut rig);
    // (The time held as A's wait begins, in the turn its first content
    // is placed in.)
    at(&mut rig, 3000);
    tracker.draw(&mut rig, a);
    at(&mut rig, 3000);
    assert_eq!(top(&rig, 3), vec![a_id, b_id, x_id], "the act didn't stack A over B over X");
    assert_eq!((shows(&rig, x_id), shows(&rig, b_id), shows(&rig, a_id)), (true, false, false), "while A waits, the group's frame didn't keep showing X");
    if close_x {
        tracker.close(&mut rig, x);
        at(&mut rig, 3016);
        assert_eq!((shows(&rig, b_id), shows(&rig, a_id)), (true, false), "X closed while A waits, B, the next that can show, doesn't");
    }
    tracker.heard.sizes.push((tracker.heard.surfaces[a].clone(), big));
    tracker.draw(&mut rig, a);
    at(&mut rig, 3032);
    assert_eq!((shows(&rig, b_id), shows(&rig, a_id)), (false, true), "drawn at its group's size, A doesn't show");
    if !close_x {
        assert!(!shows(&rig, x_id), "X still shows with A in front");
    }
    crate::shell::groups::hold_time(None);
}

#[test]
fn a_group_keeps_showing_its_front_while_a_tab_come_forward_waits_x_kept() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_group_keeps_showing_its_front_while_a_tab_come_forward_waits_x_kept", || {
        a_group_keeps_showing_its_front_while_a_tab_come_forward_waits(false)
    });
}

#[test]
fn a_group_keeps_showing_its_front_while_a_tab_come_forward_waits_x_closed() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_group_keeps_showing_its_front_while_a_tab_come_forward_waits_x_closed", || {
        a_group_keeps_showing_its_front_while_a_tab_come_forward_waits(true)
    });
}

/// A tab that was its group's front, back in front after it was away
/// while its group was made larger, shows only its tab till it has drawn
/// at the group's size: back from minimized, and put back in its group
/// after it was taken out of it. Back at the group's size with nothing
/// new to draw, it shows at once, and so does a front come back with its
/// whole group from another workspace, no other tab having shown
/// meanwhile (code review, 2026-12-19, FIX 3's finding 8).
#[test]
fn a_tab_back_in_front_waits_for_its_groups_size_again() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_tab_back_in_front_waits_for_its_groups_size_again", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", false);
        notes.heard.follow = true;
        let t0 = Instant::now();
        let at = |rig: &mut Rig, ms: u64| {
            crate::shell::groups::hold_time(Some(t0 + Duration::from_millis(ms)));
            tick(rig);
        };
        let shows = |rig: &Rig, id: u64| !window(rig, id).tab_only();
        let (x, a) = (notes.surface(), notes.surface());
        let x_id = notes.make(&mut rig, x);
        at(&mut rig, 0);
        let a_id = notes.make(&mut rig, a);
        at(&mut rig, 1000);
        assert_eq!((tabs(&rig, x_id), shows(&rig, x_id), shows(&rig, a_id)), (vec![x_id, a_id], false, true), "A isn't its group's front");
        notes.heard.hold = true;
        // X made larger, drawing the size it is asked.
        let larger = |notes: &mut Program, rig: &mut Rig| {
            let f = frame(rig, x_id);
            rig.request_ok(Request::Place { id: x_id, frame: olo_protocol::Frame { x: f.loc.x, y: f.loc.y, width: f.size.w + 40, height: f.size.h + 30 } });
            notes.draw(rig, x);
        };
        // Back from minimized.
        rig.request_ok(Request::Minimize { id: a_id });
        at(&mut rig, 2000);
        larger(&mut notes, &mut rig);
        at(&mut rig, 2016);
        // (The time held as its wait would begin.)
        at(&mut rig, 3000);
        rig.request_ok(Request::Activate { id: a_id });
        at(&mut rig, 3000);
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (true, false), "back from minimized in front of its group made larger, it showed before it drew at the group's size");
        notes.draw(&mut rig, a);
        at(&mut rig, 3016);
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (false, true), "drawn at its group's size, it doesn't show");
        // Back at its group's size, nothing new to draw.
        rig.request_ok(Request::Minimize { id: a_id });
        at(&mut rig, 5000);
        rig.request_ok(Request::Activate { id: a_id });
        at(&mut rig, 5000);
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (false, true), "back at its group's size with nothing new to draw, it didn't show at once");
        // Taken out of its group, then put back in it, made larger meanwhile.
        rig.request_ok(Request::UngroupWindow { id: a_id });
        at(&mut rig, 6000);
        larger(&mut notes, &mut rig);
        at(&mut rig, 7000);
        rig.request_ok(Request::GroupWindow { id: a_id, with: x_id, index: None });
        at(&mut rig, 7000);
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (true, false), "put back in its group made larger, it showed before it drew at the group's size");
        notes.draw(&mut rig, a);
        at(&mut rig, 7016);
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (false, true), "drawn at its group's size, it doesn't show");
        // Its whole group to another workspace and back, it with more to
        // draw: no other tab showed meanwhile, so it shows at once, and
        // no other tab does.
        notes.heard.frames = true;
        notes.draw(&mut rig, a);
        notes.heard.frames = false;
        let display = rig.state.display_of(&window(&rig, a_id)).expect("on a display").name();
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: Some(display.clone()) });
        at(&mut rig, 8000);
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: Some(display) });
        at(&mut rig, 8000);
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (false, true), "its group back from another workspace, it waited, another tab showing");
        crate::shell::groups::hold_time(None);
    });
}

/// A tab moved straight from one group into another, larger, waits there
/// to show till it has drawn at its new group's size, the frame showing
/// its front meanwhile: the tab was its old group's front, but it is new
/// to this one (code review, 2026-12-19, FIX 4's finding 1).
#[test]
fn a_tab_moved_from_another_group_waits_for_its_new_groups_size() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_tab_moved_from_another_group_waits_for_its_new_groups_size", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", false);
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        other.heard.follow = true;
        let t0 = Instant::now();
        let at = |rig: &mut Rig, ms: u64| {
            crate::shell::groups::hold_time(Some(t0 + Duration::from_millis(ms)));
            tick(rig);
        };
        let shows = |rig: &Rig, id: u64| !window(rig, id).tab_only();
        let big = (WIDTH * 3 / 4, HEIGHT * 3 / 4);
        let (x, x2) = (notes.surface(), notes.surface());
        for n in [x, x2] {
            notes.heard.sizes.push((notes.heard.surfaces[n].clone(), big));
        }
        let x_id = notes.make(&mut rig, x);
        at(&mut rig, 0);
        let x2_id = notes.make(&mut rig, x2);
        at(&mut rig, 1000);
        rig.request_ok(Request::Activate { id: x_id });
        at(&mut rig, 2000);
        let (y, b) = (other.surface(), other.surface());
        let y_id = other.make(&mut rig, y);
        at(&mut rig, 3000);
        let b_id = other.make(&mut rig, b);
        at(&mut rig, 4000);
        assert_eq!((tabs(&rig, x_id), shows(&rig, x_id), tabs(&rig, b_id), shows(&rig, b_id)), (vec![x_id, x2_id], true, vec![y_id, b_id], true), "not two groups, X and B their fronts");
        assert_ne!(frame(&rig, x_id).size, frame(&rig, b_id).size, "the two groups are one size");
        other.heard.hold = true;
        // (The time held as its wait would begin.)
        at(&mut rig, 5000);
        rig.request_ok(Request::GroupWindow { id: b_id, with: x_id, index: None });
        at(&mut rig, 5000);
        assert!(tabs(&rig, x_id).contains(&b_id), "B isn't in X's group");
        assert_eq!((shows(&rig, x_id), shows(&rig, b_id)), (true, false), "moved into a larger group, B showed before it drew at its size");
        other.draw(&mut rig, b);
        at(&mut rig, 5016);
        assert_eq!((shows(&rig, x_id), shows(&rig, b_id)), (false, true), "drawn at its new group's size, B doesn't show");
        crate::shell::groups::hold_time(None);
    });
}

/// A window that stays on top as its group forms hasn't come forward, and
/// a window with no content yet was never shown: a window of an act
/// opened behind X, its app's only window, joins X's group as it first
/// draws while X has a frame to come, and X keeps showing, before the act
/// is done and after, till the new window has drawn at the group's size
/// (code review, 2026-12-19, FIX 4's finding 2).
#[test]
fn a_window_opened_behind_its_groups_front_doesnt_show_in_its_place() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_opened_behind_its_groups_front_doesnt_show_in_its_place", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        let t0 = Instant::now();
        let at = |rig: &mut Rig, ms: u64| {
            crate::shell::groups::hold_time(Some(t0 + Duration::from_millis(ms)));
            tick(rig);
        };
        let shows = |rig: &Rig, id: u64| !window(rig, id).tab_only();
        let big = (WIDTH * 3 / 4, HEIGHT * 3 / 4);
        let (x, a) = (tracker.surface(), tracker.surface());
        tracker.heard.sizes.push((tracker.heard.surfaces[x].clone(), big));
        let x_id = tracker.make(&mut rig, x);
        at(&mut rig, 0);
        tracker.heard.hold = true;
        let act = tracker.group();
        tracker.add(&act, a, 0);
        let a_id = tracker.begin(&mut rig, a);
        tracker.sync(&mut rig);
        at(&mut rig, 1000);
        // X asks for a frame as it draws, and A draws its first content,
        // with no turn between.
        tracker.heard.frames = true;
        tracker.draw(&mut rig, x);
        tracker.heard.frames = false;
        tracker.draw(&mut rig, a);
        at(&mut rig, 1000);
        assert!(tabs(&rig, x_id).contains(&a_id), "A isn't in X's group");
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (true, false), "as A joined behind it, X didn't keep showing");
        // (The time held as A's wait begins, as the act raises it.)
        at(&mut rig, 2000);
        act.done();
        tracker.sync(&mut rig);
        at(&mut rig, 2000);
        assert_eq!(top(&rig, 2), vec![a_id, x_id], "the act didn't bring A up");
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (true, false), "brought up before it drew at its group's size, A showed");
        tracker.heard.sizes.push((tracker.heard.surfaces[a].clone(), big));
        tracker.draw(&mut rig, a);
        at(&mut rig, 2016);
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (false, true), "drawn at its group's size, A doesn't show");
        crate::shell::groups::hold_time(None);
    });
}

/// A tab come forward to wait shows at once when the window shown
/// meanwhile goes and none left in its group can show: the others hidden
/// in a stack of tabs (code review, 2026-12-19, FIX 4's finding 3).
#[test]
fn a_waiting_tab_shows_once_none_of_its_group_can_show_meanwhile() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_waiting_tab_shows_once_none_of_its_group_can_show_meanwhile", || {
        let mut rig = Rig::start();
        let mut files = Program::connect(&mut rig, "olo.test.files", true);
        let t0 = Instant::now();
        let at = |rig: &mut Rig, ms: u64| {
            crate::shell::groups::hold_time(Some(t0 + Duration::from_millis(ms)));
            tick(rig);
        };
        let shows = |rig: &Rig, id: u64| !window(rig, id).tab_only();
        let (h1, h2, x, a) = (files.surface(), files.surface(), files.surface(), files.surface());
        let ids: Vec<u64> = [h1, h2, x, a].iter().map(|&n| files.make(&mut rig, n)).collect();
        let [h1_id, h2_id, x_id, a_id] = ids[..] else { unreachable!() };
        at(&mut rig, 0);
        let front_w = window(&rig, a_id);
        let tabs_of = rig.state.bundle_frame(&front_w).unwrap().candidates(None).unwrap();
        rig.state.bundle_tabs(&front_w, &tabs_of).unwrap();
        at(&mut rig, 1000);
        let act = files.group();
        files.add(&act, x, 0);
        files.add(&act, a, 1);
        act.done();
        files.sync(&mut rig);
        at(&mut rig, 2000);
        assert_eq!((front(&rig)[0], shows(&rig, x_id), shows(&rig, a_id)), (x_id, true, false), "X and A not out of the stack, X in front");
        assert!([h1_id, h2_id].iter().all(|&h| window(&rig, h).decoration().bundle.as_ref().is_some_and(|b| b.hidden)), "the other two aren't hidden in the stack");
        // A, behind, with a frame to come as it comes forward.
        files.heard.frames = true;
        files.draw(&mut rig, a);
        files.heard.frames = false;
        at(&mut rig, 3000);
        rig.request_ok(Request::Activate { id: a_id });
        at(&mut rig, 3000);
        assert_eq!((shows(&rig, x_id), shows(&rig, a_id)), (true, false), "come forward with a frame to come, A didn't wait, X showing");
        files.close(&mut rig, x);
        at(&mut rig, 3016);
        assert_eq!((shows(&rig, a_id), shows(&rig, h1_id), shows(&rig, h2_id)), (true, false, false), "X gone and the rest hidden, A didn't show at once");
        crate::shell::groups::hold_time(None);
    });
}

/// Which window of the group unmaps with its toplevel kept, in
/// `a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group`.
#[derive(Clone, Copy, PartialEq)]
enum Unmaps {
    /// X, the front shown while A waits, with B, a tab that can show.
    Front,
    /// X, with nothing else in the group.
    FrontAlone,
    /// A itself, as it waits.
    Waiting,
}

/// A window unmapped by a null buffer, its toplevel kept, has nothing to
/// show, so its group's frame shows another: in a group made by hand
/// (whose windows' apps don't group them), A, come forward from behind
/// X, the front, over B, waits to draw at the group's size, X showing
/// meanwhile. X unmapped, B, the next that can show, shows, and A once it
/// has drawn; with no B, A shows at once. A unmapped as it waits, X keeps
/// showing (code review, 2026-12-19, FIX 5's finding 2).
fn a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group(unmaps: Unmaps) {
    let mut rig = Rig::start();
    // (Its apps don't group their windows: the group is one by hand, kept
    // as a window unmapped loses its app id.)
    for app in ["olo.test.one", "olo.test.two", "olo.test.three"] {
        rig.state.settings.tiling.ungrouped_apps.push(app.into());
    }
    let mut one = Program::connect(&mut rig, "olo.test.one", false);
    let mut two = Program::connect(&mut rig, "olo.test.two", false);
    let mut three = Program::connect(&mut rig, "olo.test.three", false);
    for p in [&mut one, &mut two, &mut three] {
        p.heard.follow = true;
    }
    let t0 = Instant::now();
    let at = |rig: &mut Rig, ms: u64| {
        crate::shell::groups::hold_time(Some(t0 + Duration::from_millis(ms)));
        tick(rig);
    };
    let shows = |rig: &Rig, id: Option<u64>| id.is_some_and(|id| !window(rig, id).tab_only());
    let (x, b, a) = (one.surface(), two.surface(), three.surface());
    let x_id = one.make(&mut rig, x);
    at(&mut rig, 0);
    let b_id = (unmaps != Unmaps::FrontAlone).then(|| {
        let b_id = two.make(&mut rig, b);
        at(&mut rig, 1000);
        rig.request_ok(Request::GroupWindow { id: b_id, with: x_id, index: None });
        at(&mut rig, 2000);
        b_id
    });
    let a_id = three.make(&mut rig, a);
    at(&mut rig, 3000);
    rig.request_ok(Request::GroupWindow { id: a_id, with: x_id, index: None });
    at(&mut rig, 4000);
    if let Some(b_id) = b_id {
        rig.request_ok(Request::Activate { id: b_id });
        at(&mut rig, 5000);
    }
    rig.request_ok(Request::Activate { id: x_id });
    at(&mut rig, 6000);
    assert_eq!((tabs(&rig, x_id).len(), shows(&rig, Some(x_id)), shows(&rig, b_id), shows(&rig, Some(a_id))), (2 + b_id.is_some() as usize, true, false, false), "not one group with X its front");
    // Its group made larger while A, behind, draws nothing.
    three.heard.hold = true;
    let f = frame(&rig, x_id);
    rig.request_ok(Request::Place { id: x_id, frame: olo_protocol::Frame { x: f.loc.x, y: f.loc.y, width: f.size.w + 40, height: f.size.h + 30 } });
    one.sync(&mut rig);
    one.sync(&mut rig);
    two.sync(&mut rig);
    at(&mut rig, 6500);
    // A brought forward: it waits. (The time held as its wait begins.)
    at(&mut rig, 7000);
    rig.request_ok(Request::Activate { id: a_id });
    at(&mut rig, 7000);
    assert_eq!(top(&rig, 2), vec![a_id, x_id], "A wasn't brought forward over X");
    assert_eq!((shows(&rig, Some(x_id)), shows(&rig, b_id), shows(&rig, Some(a_id))), (true, false, false), "while A waits, the group's frame didn't keep showing X");
    match unmaps {
        Unmaps::Front => {
            one.unmap(&mut rig, x);
            at(&mut rig, 7016);
            assert_eq!((shows(&rig, Some(x_id)), shows(&rig, b_id), shows(&rig, Some(a_id))), (false, true, false), "X unmapped while A waits, B, the next that can show, doesn't");
        }
        Unmaps::FrontAlone => {
            one.unmap(&mut rig, x);
            at(&mut rig, 7016);
            assert_eq!((shows(&rig, Some(x_id)), shows(&rig, Some(a_id))), (false, true), "X unmapped while A waits, none other in its group, A doesn't show at once");
            crate::shell::groups::hold_time(None);
            return;
        }
        Unmaps::Waiting => {
            three.unmap(&mut rig, a);
            at(&mut rig, 7016);
            assert_eq!((shows(&rig, Some(x_id)), shows(&rig, b_id), shows(&rig, Some(a_id))), (true, false, false), "A unmapped as it waits, the group's frame didn't keep showing X");
            crate::shell::groups::hold_time(None);
            return;
        }
    }
    three.draw(&mut rig, a);
    at(&mut rig, 7032);
    assert_eq!((shows(&rig, Some(x_id)), shows(&rig, b_id), shows(&rig, Some(a_id))), (false, false, true), "drawn at its group's size, A doesn't show");
    crate::shell::groups::hold_time(None);
}

#[test]
fn a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group_front() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group_front", || {
        a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group(Unmaps::Front)
    });
}

#[test]
fn a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group_front_alone() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group_front_alone", || {
        a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group(Unmaps::FrontAlone)
    });
}

#[test]
fn a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group_waiting() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group_waiting", || {
        a_window_unmapped_with_its_toplevel_kept_isnt_shown_by_its_group(Unmaps::Waiting)
    });
}

/// A wait to show begun by a paint, before the turn of the loop that
/// syncs the groups, has the screen woken at its own deadline, so the
/// tab shows then though nothing else comes (code review, 2026-12-19,
/// FIX 3's finding 9).
#[test]
fn a_wait_begun_by_a_paint_wakes_the_screen_at_its_deadline() {
    isolated("input_handler::touch_input_tests::raise_group_tests::a_wait_begun_by_a_paint_wakes_the_screen_at_its_deadline", || {
        let mut rig = Rig::start();
        // (Every wait of the test's begins in the past, so a wake armed
        // for one is due at the next look, never later in the test.)
        let base = Instant::now() - Duration::from_secs(10);
        crate::shell::groups::hold_time(Some(base));
        let mut notes = Program::connect(&mut rig, "olo.test.notes", false);
        notes.heard.follow = true;
        let (x, b) = (notes.surface(), notes.surface());
        let x_id = notes.make(&mut rig, x);
        tick(&mut rig);
        let b_id = notes.make(&mut rig, b);
        tick(&mut rig);
        rig.request_ok(Request::Activate { id: x_id });
        tick(&mut rig);
        // Its group made larger while B, behind, draws nothing.
        notes.heard.hold = true;
        let f = frame(&rig, x_id);
        rig.request_ok(Request::Place { id: x_id, frame: olo_protocol::Frame { x: f.loc.x, y: f.loc.y, width: f.size.w + 40, height: f.size.h + 30 } });
        notes.draw(&mut rig, x);
        tick(&mut rig);
        assert_eq!((window(&rig, x_id).tab_only(), window(&rig, b_id).tab_only()), (false, true), "X isn't its group's front with B a tab behind");
        // B brought forward, and a paint marks it before a turn does.
        let began = base + Duration::from_secs(1);
        crate::shell::groups::hold_time(Some(began));
        rig.state.space.raise_element(&window(&rig, b_id), true);
        crate::shell::groups::mark_behind(&rig.state.space);
        assert_eq!((window(&rig, x_id).tab_only(), window(&rig, b_id).tab_only()), (false, true), "brought forward before it drew at its group's size, B showed");
        // The loop's turn after that paint, its own work not due yet.
        rig.state.last_tick = Some(Instant::now());
        rig.state.tick();
        rig.state.backend_data.woken.clear();
        crate::shell::groups::hold_time(Some(began + crate::shell::groups::FRONTING));
        rig.step();
        assert!(!rig.state.backend_data.woken.is_empty(), "the screen wasn't woken at the wait's deadline: it could rest on X");
        crate::shell::groups::mark_behind(&rig.state.space);
        assert_eq!((window(&rig, x_id).tab_only(), window(&rig, b_id).tab_only()), (true, false), "at the wait's deadline B doesn't show");
        crate::shell::groups::hold_time(None);
    });
}

/// Dialogs held for their window get the keyboard once, as they come up:
/// two held for one window and drawn the other way round, the one drawn
/// last in front with it, and no keyboard on the other on the way; with
/// another window given the keyboard meanwhile, both directly over their
/// window in the order they drew, under that window, neither with it;
/// one whose window got the keyboard back while it waited, and one given
/// a shown window with the keyboard for its parent, each in front with
/// it (code review, 2026-12-19, FIX 3's finding 1).
#[test]
fn held_dialogs_get_the_keyboard_once_as_they_come_up() {
    isolated("input_handler::touch_input_tests::raise_group_tests::held_dialogs_get_the_keyboard_once_as_they_come_up", || {
        let mut rig = Rig::start();
        let mut notes = Program::connect(&mut rig, "olo.test.notes", true);
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        rig.state.settings.tiling.ungrouped_apps.extend(["olo.test.notes".into(), "olo.test.other".into()]);
        notes.heard.hold = true;
        let place = |rig: &Rig, id: u64| front(rig).iter().position(|&w| w == id).expect("on screen");
        // Two held for one window, the one made last drawn first.
        let (pair, early, late) = (notes.surface(), notes.surface(), notes.surface());
        let pair_id = notes.begin(&mut rig, pair);
        let early_id = notes.begin_child(&mut rig, early, Some(pair));
        let late_id = notes.begin_child(&mut rig, late, Some(pair));
        notes.draw(&mut rig, late);
        notes.draw(&mut rig, early);
        notes.entered(&mut rig);
        notes.draw(&mut rig, pair);
        tick(&mut rig);
        assert_eq!((top(&rig, 3), focused(&rig)), (vec![early_id, late_id, pair_id], Some(early_id)), "the dialog drawn last isn't in front with the keyboard");
        assert_eq!((active(&rig, early_id), active(&rig, late_id)), (true, false), "the dialog under the other looks active");
        assert_eq!(notes.entered(&mut rig), vec![early], "the keyboard went through the other dialog on its way");
        // Another window given the keyboard after both drew.
        for late_drawn_first in [false, true] {
            let (w, a, b) = (notes.surface(), notes.surface(), notes.surface());
            let w_id = notes.begin(&mut rig, w);
            let a_id = notes.begin_child(&mut rig, a, Some(w));
            let b_id = notes.begin_child(&mut rig, b, Some(w));
            let [(first, first_id), (last, last_id)] = if late_drawn_first { [(b, b_id), (a, a_id)] } else { [(a, a_id), (b, b_id)] };
            notes.draw(&mut rig, first);
            notes.draw(&mut rig, last);
            let other_id = other.open(&mut rig);
            notes.entered(&mut rig);
            notes.draw(&mut rig, w);
            tick(&mut rig);
            let order = if late_drawn_first { "the later made drawn first" } else { "the earlier made drawn first" };
            assert_eq!((front(&rig)[0], focused(&rig), active(&rig, other_id)), (other_id, Some(other_id), true), "{order}: the window given the keyboard lost it");
            assert_eq!(
                [place(&rig, last_id) + 1, place(&rig, first_id) + 1],
                [place(&rig, first_id), place(&rig, w_id)],
                "{order}: the dialogs aren't directly over their window in the order they drew"
            );
            assert_eq!((active(&rig, first_id), active(&rig, last_id), notes.entered(&mut rig)), (false, false, vec![]), "{order}: a dialog had the keyboard or looked as if it had");
        }
        // Its window given the keyboard back while it waited.
        let (back, back_dialog) = (notes.surface(), notes.surface());
        let back_id = notes.begin(&mut rig, back);
        let back_dialog_id = notes.begin_child(&mut rig, back_dialog, Some(back));
        notes.draw(&mut rig, back_dialog);
        other.open(&mut rig);
        rig.request_ok(Request::Activate { id: back_id });
        tick(&mut rig);
        assert_eq!(focused(&rig), Some(back_id), "the window didn't get the keyboard back");
        notes.entered(&mut rig);
        notes.draw(&mut rig, back);
        tick(&mut rig);
        assert_eq!(
            (front(&rig)[0], focused(&rig), notes.entered(&mut rig)),
            (back_dialog_id, Some(back_dialog_id), vec![back_dialog]),
            "its window with the keyboard, the dialog didn't come up with it"
        );
        // A dialog over a held dialog, both held for their window: with
        // the window given the keyboard back, the one in front comes up
        // with it, the keyboard going once, to it; with another window
        // keeping it, the chain stays behind directly over its window
        // (code review, 2026-12-19, FIX 4's finding 4).
        for other_keeps in [false, true] {
            let (p, dd, u) = (notes.surface(), notes.surface(), notes.surface());
            let p_id = notes.begin(&mut rig, p);
            let d_id = notes.begin_child(&mut rig, dd, Some(p));
            let u_id = notes.begin_child(&mut rig, u, Some(dd));
            notes.draw(&mut rig, dd);
            notes.draw(&mut rig, u);
            let other_id = other.open(&mut rig);
            if !other_keeps {
                rig.request_ok(Request::Activate { id: p_id });
                tick(&mut rig);
                assert_eq!(focused(&rig), Some(p_id), "the window didn't get the keyboard back");
            }
            notes.entered(&mut rig);
            notes.draw(&mut rig, p);
            tick(&mut rig);
            let chain = [place(&rig, u_id), place(&rig, d_id), place(&rig, p_id)];
            if other_keeps {
                assert_eq!(
                    (front(&rig)[0], focused(&rig), [chain[0] + 1, chain[1] + 1]),
                    (other_id, Some(other_id), [chain[1], chain[2]]),
                    "with another window keeping the keyboard, the chain isn't directly over its window under that window"
                );
                assert_eq!(
                    (active(&rig, u_id), active(&rig, d_id), notes.entered(&mut rig)),
                    (false, false, vec![]),
                    "with another window keeping the keyboard, a dialog of the chain had it or looked as if it had"
                );
            } else {
                assert_eq!((chain, focused(&rig)), ([0, 1, 2], Some(u_id)), "the dialog over a held dialog didn't come up in front with the keyboard");
                assert_eq!((active(&rig, u_id), active(&rig, d_id), notes.entered(&mut rig)), (true, false, vec![u]), "the keyboard didn't go once, to the dialog in front");
            }
        }
        // Given a shown window with the keyboard for its parent.
        let (unshown, moved, given) = (notes.surface(), notes.surface(), notes.surface());
        notes.begin(&mut rig, unshown);
        let moved_id = notes.begin_child(&mut rig, moved, Some(unshown));
        notes.draw(&mut rig, moved);
        let given_id = notes.begin(&mut rig, given);
        notes.draw(&mut rig, given);
        tick(&mut rig);
        assert_eq!(focused(&rig), Some(given_id), "the shown window doesn't have the keyboard");
        notes.entered(&mut rig);
        notes.reparent(&mut rig, moved, Some(given));
        tick(&mut rig);
        assert_eq!(
            (front(&rig)[0], focused(&rig), notes.entered(&mut rig)),
            (moved_id, Some(moved_id), vec![moved]),
            "given a window with the keyboard for its parent, the dialog didn't come up with it"
        );
    });
}

/// An act's window launched to another display, where nothing has the
/// keyboard, is moved there as it first draws without taking the
/// keyboard: the act gives it, once, when it is done (code review,
/// 2026-12-19, finding 17).
#[test]
fn an_acts_window_launched_to_another_display_waits_for_its_act_for_the_keyboard() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_acts_window_launched_to_another_display_waits_for_its_act_for_the_keyboard", || {
        let mut rig = Rig::start();
        let mut tracker = Program::connect(&mut rig, "olo.test.tracker", true);
        tracker.heard.hold = true;
        let to = rig.panels[1].clone();
        let act = tracker.group();
        let folder = tracker.surface();
        tracker.add(&act, folder, 0);
        let folder_id = tracker.begin(&mut rig, folder);
        // (What xdg_activation's request with a launch token for the other
        // display sets, before the window's first content.)
        *window(&rig, folder_id).meta().launch_place.borrow_mut() = Some((to.name(), rig.state.showing(&to)));
        tracker.draw(&mut rig, folder);
        tick(&mut rig);
        assert_eq!(rig.state.display_of(&window(&rig, folder_id)).as_ref(), Some(&to), "the window wasn't moved where it was launched to");
        assert_eq!((tracker.entered(&mut rig), focused(&rig)), (vec![], None), "the act's window took the keyboard before its act was done");
        act.done();
        tracker.sync(&mut rig);
        tick(&mut rig);
        assert_eq!((tracker.entered(&mut rig), focused(&rig)), (vec![folder], Some(folder_id)), "the act didn't give its window the keyboard once");
    });
}

/// The place of an alert over a window, which the person had left for
/// another program's as its program went: the alert's program is back
/// (the same process on a new connection, as after it re-executed for an
/// upgrade, or after app_server restarted), its window brought forward,
/// then an alert over it.
struct Returned {
    /// The returning alert's place on the screen, and whether it was put
    /// back there.
    at: Option<(i32, i32)>,
    put_back: bool,
    alert: u64,
    /// The program's other window, when it came back too.
    other: Option<u64>,
    app: Program,
}

/// How the program with the alert came back.
#[derive(Clone, Copy, PartialEq)]
enum Back {
    /// To the same app_server.
    Alone,
    /// After app_server restarted: its places saved to a file and read
    /// back, where window ids start again.
    Restarted,
    /// After app_server restarted while the program was back once
    /// already, its window claimed but not drawn yet (so not shown) as
    /// app_server saved its places.
    RestartedWhileHeld,
}

/// Which window had the keyboard as the program with the alert went.
#[derive(Clone, Copy, PartialEq)]
enum Had {
    /// Another program's.
    Another,
    /// The window the alert was over.
    Its,
    /// The program's other window, which comes back too.
    Other,
}

/// Older sessions could save a document with the keyboard even under a
/// modal alert. Recreate that seat state and the original sibling order.
/// A current Activate would also raise the alert over the Find panel.
fn activate_before_restart(rig: &mut Rig, id: u64) {
    let owner = window(rig, id);
    if rig.state.alert_over(&owner).is_some() {
        rig.state.space.raise_element(&owner, true);
        rig.state.keep_children_above();
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        keyboard.set_focus(&mut rig.state, Some(owner.into()), smithay::utils::SERIAL_COUNTER.next_serial());
    } else {
        rig.request_ok(Request::Activate { id });
    }
    assert_eq!(focused(rig), Some(id), "the old session had the keyboard on this window");
}

/// Two programs of one name can't run at once: the second says so in an
/// alert, and ends. The person quits the first and opens the second. Its
/// window has the alert's title, and opens as a new one, not where the
/// alert was.
#[test]
fn an_apps_window_does_not_open_where_its_alert_was() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_apps_window_does_not_open_where_its_alert_was", || {
        let mut rig = Rig::start();
        let mut refused = Program::connect(&mut rig, "olo.test.app", false);
        let alert = refused.surface();
        refused.begin_alert(&mut rig, alert, None);
        let alert_id = refused.drawn(&mut rig, alert);
        rig.state.space.map_element(window(&rig, alert_id), KEPT, false);
        refused.close(&mut rig, alert);
        refused.quit(&mut rig);

        let mut app = Program::connect(&mut rig, "olo.test.app", false);
        let first = app.surface();
        let id = app.make(&mut rig, first);
        let w = window(&rig, id);
        assert_ne!(rig.state.space.element_location(&w).map(|at| (at.x, at.y)), Some(KEPT), "the window opened where the alert was");
        assert!(!w.meta().put_back.get());
    });
}

/// An alert gone with its program: the program's window (surface 0),
/// another window, and an alert, surface `old` (1, titled as the alert
/// that comes back is, or 2), over `over` of those windows or none,
/// moved to `KEPT`, with the keyboard in the window `had` names (`o`,
/// another program's, for [`Had::Another`]); and app_server, as `back`
/// says, ready for the program to come back. Not `modal`, it is a
/// dialog that isn't an alert (a Find panel).
fn alert_went(rig: &mut Rig, o: u64, old: usize, over: Option<usize>, back: Back, had: Had, modal: bool) {
    rig.state.layout.clear();
    let mut before = Program::connect(rig, "olo.test.app", false);
    let (doc, _, _) = (before.surface(), before.surface(), before.surface());
    let doc_id = before.make(rig, doc);
    let other_id = before.make(rig, 3 - old);
    if modal {
        before.begin_alert(rig, old, over);
    } else {
        before.begin_child(rig, old, over);
    }
    let alert_id = before.drawn(rig, old);
    rig.state.space.map_element(window(rig, alert_id), KEPT, false);
    let had_id = match had {
        Had::Another => o,
        Had::Its => doc_id,
        Had::Other => other_id,
    };
    activate_before_restart(rig, had_id);
    if back == Back::Restarted {
        rig.state.save_layout();
    }
    before.quit(rig);
    if back == Back::RestartedWhileHeld {
        let mut again = Program::connect(rig, "olo.test.app", false);
        again.heard.hold = true;
        let doc = again.surface();
        again.begin(rig, doc);
        rig.state.save_layout();
        again.quit(rig);
    }
    if back != Back::Alone {
        rig.state.layout = crate::layout::load();
        assert!(rig.state.layout.iter().all(|p| p.id == 0), "the places read back kept this app_server's ids");
    }
}

/// The program's window (surface 0) and windows of its over it,
/// surfaces 1 and on, in that order: each an alert where `kids` says so,
/// else a dialog that isn't one (a Find panel); the keyboard in the
/// program's window, or in `had` (another program's); then the program
/// gone, and (`Back::Restarted`) its places saved and read back, as
/// after a restart, or (`Back::Alone`) kept in memory.
fn went_over(rig: &mut Rig, kids: &[bool], back: Back, had: Option<u64>) {
    rig.state.layout.clear();
    let mut before = Program::connect(rig, "olo.test.app", false);
    let doc = before.surface();
    let doc_id = before.make(rig, doc);
    let mut ids = Vec::new();
    for &modal in kids {
        let n = before.surface();
        if modal {
            before.begin_alert(rig, n, Some(doc));
        } else {
            before.begin_child(rig, n, Some(doc));
        }
        ids.push(before.drawn(rig, n));
    }
    let had = had.unwrap_or(doc_id);
    activate_before_restart(rig, had);
    assert!(ids.windows(2).all(|w| depth(rig, w[0]) < depth(rig, w[1])), "the windows over the program's window weren't stacked in the order they opened");
    if back == Back::Restarted {
        rig.state.save_layout();
    }
    before.quit(rig);
    if back == Back::Restarted {
        rig.state.layout = crate::layout::load();
    }
}

/// Window `id`'s place in the stacking, bottom first.
fn depth(rig: &Rig, id: u64) -> Option<usize> {
    rig.state.space.elements().position(|w| w.id() == id)
}

#[test]
fn a_restored_panel_can_refit_before_its_document_draws() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::a_restored_panel_can_refit_before_its_document_draws",
        &[("WAYLAND_DISPLAY", "wayland-panel-fit")],
        || {
            for (parent, legacy) in [(false, false), (true, false), (false, true)] {
                let mut rig = Rig::start();
                let open = |app: &mut Program, rig: &mut Rig| {
                    let (doc, panel) = (app.surface(), app.surface());
                    let id = app.begin(rig, doc);
                    if parent {
                        app.begin_child(rig, panel, Some(doc));
                    } else {
                        app.begin_panel(rig, panel);
                    }
                    (doc, panel, id)
                };
                let mut before = Program::connect(&mut rig, "olo.test.editor", false);
                let (doc, panel, id) = open(&mut before, &mut rig);
                before.drawn(&mut rig, doc);
                before.drawn(&mut rig, panel);
                activate_before_restart(&mut rig, id);
                rig.state.save_layout();
                before.quit(&mut rig);
                rig.state.layout = crate::layout::load();
                if legacy {
                    let mut old = serde_json::to_value(&rig.state.layout).unwrap();
                    for place in old.as_array_mut().unwrap() {
                        place.as_object_mut().unwrap().remove("slot");
                    }
                    rig.state.layout = serde_json::from_value(old).unwrap();
                }

                let mut app = Program::connect(&mut rig, "olo.test.editor", false);
                app.heard.hold = true;
                let (doc, panel, id) = open(&mut app, &mut rig);
                app.draw(&mut rig, panel);
                let panel_id = app.drawn(&mut rig, panel);
                let first = frame(&rig, panel_id);
                app.heard.sizes.push((app.heard.surfaces[panel].clone(), (240, 180)));
                app.draw(&mut rig, panel);
                assert!(frame(&rig, panel_id).size.h < first.size.h);
                app.draw(&mut rig, doc);
                app.drawn(&mut rig, doc);
                assert_eq!(focused(&rig), Some(id), "the refitted panel kept the keyboard, parent={parent}, legacy={legacy}");
            }
        },
    );
}

#[test]
fn a_restored_dialog_stays_on_its_display_after_a_scale_or_content_change() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::a_restored_dialog_stays_on_its_display_after_a_scale_or_content_change",
        &[("WAYLAND_DISPLAY", "wayland-panel-room")],
        || {
            let panel = |rig: &mut Rig, size: (i32, i32)| {
                let mut app = Program::connect(rig, "olo.test.review", false);
                let n = app.surface();
                app.heard.sizes.push((app.heard.surfaces[n].clone(), size));
                app.heard.hold = size.0 == WIDTH;
                app.begin_panel(rig, n);
                if app.heard.hold {
                    // Draw at the new size first. Then answer any smaller
                    // configure the compositor sent to fit the frame.
                    app.sync(rig);
                    app.heard.follow = true;
                    app.draw(rig, n);
                    app.draw(rig, n);
                }
                let id = app.drawn(rig, n);
                (app, id)
            };
            let small = (120, 80);
            for (why, x, y, size, scale, overhang) in [
                ("left over the edge on purpose", 555, 390, small, 1., true),
                ("wider than before", 500, 16, (300, 80), 1., false),
                ("taller than before", 500, 350, (120, 180), 1., false),
                ("wider than the display with its frame", 0, 12, (WIDTH, 80), 1., false),
                ("larger scale", 500, 350, small, 2., false),
            ] {
                let mut rig = Rig::start();
                // Rig starts with two 1× outputs. Tell the settings
                // code their initial scale so the 2× change takes effect.
                rig.state.settings.display.scale = 1.;
                let (before, id) = panel(&mut rig, small);
                let saved = olo_protocol::Frame { x, y, ..listed(&mut rig, id).frame.unwrap() };
                rig.request_ok(Request::Place { id, frame: saved });
                assert_eq!(listed(&mut rig, id).frame, Some(saved));
                rig.state.save_layout();
                before.quit(&mut rig);
                rig.state.layout = crate::layout::load();
                if scale != 1. {
                    let mut settings = rig.state.settings.clone();
                    settings.display.scale = scale;
                    for config in settings.display.outputs.values_mut() {
                        config.scale = None;
                    }
                    rig.state.set_settings(settings);
                }
                let display = rig.state.space.output_geometry(&rig.panels[0]).unwrap();
                if scale != 1. {
                    assert_eq!((display.size.w, display.size.h), (WIDTH / 2, HEIGHT / 2));
                }
                let (_app, id) = panel(&mut rig, size);
                let first = frame(&rig, id);
                if size.0 == WIDTH {
                    assert!(first.size.w > WIDTH / 2, "the dialog reverted to its old width");
                }
                rig.state.check_restored();
                if overhang {
                    assert_eq!(listed(&mut rig, id).frame, Some(saved), "{why}");
                } else {
                    let settled = frame(&rig, id);
                    assert!(display.contains_rect(settled), "{why}: {first:?} became {settled:?} on {display:?}");
                    assert!(display.contains_rect(first), "{why}: the first frame {first:?} missed {display:?}");
                    assert_eq!(settled, first, "{why}: the last check moved the dialog again");
                }
            }
        },
    );
}

#[test]
fn checking_restored_windows_keeps_their_tabs_clear_of_deskbar() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::checking_restored_windows_keeps_their_tabs_clear_of_deskbar",
        &[("WAYLAND_DISPLAY", "wayland-panel-place")],
        || {
            use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Anchor;
            let panel = |rig: &mut Rig| {
                let mut app = Program::connect(rig, "olo.test.review", false);
                let n = app.surface();
                app.heard.sizes.push((app.heard.surfaces[n].clone(), (120, 80)));
                app.begin_panel(rig, n);
                let id = app.drawn(rig, n);
                (app, id)
            };
            let right = Anchor::Top | Anchor::Right;
            for (anchor, x, y, late, hidden) in [
                (right, 500, 12, false, true),
                (Anchor::Bottom | Anchor::Left, 8, 300, false, true),
                (Anchor::Top | Anchor::Left | Anchor::Right, 80, 2, false, true),
                // A reachable tab at the edge, and a panel below the short column.
                (right, 400, 12, true, false),
                (right, 500, 226, false, false),
            ] {
                let mut rig = Rig::start();
                let (before, id) = panel(&mut rig);
                let saved = olo_protocol::Frame { x, y, ..listed(&mut rig, id).frame.unwrap() };
                rig.request_ok(Request::Place { id, frame: saved });
                assert_eq!(listed(&mut rig, id).frame, Some(saved));
                rig.state.save_layout();
                before.quit(&mut rig);
                rig.state.layout = crate::layout::load();

                let mut bar = super::Window::framed(&mut rig, 1);
                let early = late.then(|| panel(&mut rig));
                let (surface, layer) = bar.open_deskbar(&mut rig, "DSI-1");
                if anchor != right {
                    layer.set_anchor(anchor);
                    if anchor.contains(Anchor::Left | Anchor::Right) {
                        layer.set_size(0, 32);
                        layer.set_exclusive_zone(32);
                    }
                    surface.commit();
                    bar.sync(&mut rig);
                    bar.sync(&mut rig);
                }
                let (_app, id) = early.unwrap_or_else(|| panel(&mut rig));
                let settled = listed(&mut rig, id).frame.unwrap();
                if hidden {
                    let area = rig.state.usable_area(&rig.panels[0]).unwrap();
                    assert!(area.contains_rect(frame(&rig, id)), "{anchor:?} hid the restored tab at {settled:?}");
                } else {
                    assert_eq!(settled, saved, "{anchor:?} moved a reachable window");
                }
                rig.state.check_restored();
                assert_eq!(listed(&mut rig, id).frame, Some(settled), "{anchor:?} moved a second time");
            }
        },
    );
}

/// A file chooser can open between a returning Terminal's first configure
/// and its first buffer. Either client may draw first.
#[test]
fn a_new_file_panel_keeps_the_keyboard_as_another_program_returns() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::a_new_file_panel_keeps_the_keyboard_as_another_program_returns",
        &[("WAYLAND_DISPLAY", "wayland-panel-back")],
        || {
            #[derive(Debug, PartialEq)]
            enum Case {
                TerminalFirst,
                PanelFirst,
                NoPanel,
                AnotherWindow,
            }
            use Case::*;
            for case in [TerminalFirst, PanelFirst, NoPanel, AnotherWindow] {
                let mut rig = Rig::start();
                went_over(&mut rig, &[], Back::Restarted, None);
                let mut terminal = Program::connect(&mut rig, "olo.test.app", false);
                terminal.heard.hold = true;
                let doc = terminal.surface();
                let doc_id = terminal.begin(&mut rig, doc);
                assert_eq!(focused(&rig), Some(doc_id));
                if case == NoPanel {
                    terminal.draw(&mut rig, doc);
                    terminal.drawn(&mut rig, doc);
                    assert_eq!(focused(&rig), Some(doc_id));
                    continue;
                }
                let mut portal = Program::connect(&mut rig, "olo.test.files", false);
                portal.heard.hold = true;
                let panel = portal.surface();
                let panel_id = portal.begin_panel(&mut rig, panel);
                assert_eq!(focused(&rig), Some(panel_id));
                if case == PanelFirst {
                    portal.draw(&mut rig, panel);
                    portal.drawn(&mut rig, panel);
                }
                terminal.draw(&mut rig, doc);
                terminal.drawn(&mut rig, doc);
                if case == AnotherWindow {
                    let mut other = Program::connect(&mut rig, "olo.test.other", false);
                    let chosen = other.open(&mut rig);
                    portal.draw(&mut rig, panel);
                    portal.drawn(&mut rig, panel);
                    assert_eq!(focused(&rig), Some(chosen), "the late panel took the keyboard from a new window");
                    continue;
                }
                if case == TerminalFirst {
                    portal.draw(&mut rig, panel);
                    portal.drawn(&mut rig, panel);
                }
                assert_eq!(focused(&rig), Some(panel_id), "{case:?}");
                assert!(active(&rig, panel_id) && !active(&rig, doc_id));
                assert!(depth(&rig, panel_id).unwrap() > depth(&rig, doc_id).unwrap());
                portal.close(&mut rig, panel);
                assert_eq!(focused(&rig), Some(doc_id));
            }
        },
    );
}

/// An alert gone with its program as [`alert_went`] says, then the
/// program back as [`Returned`] says: its window, its other window too
/// if that had the keyboard (else its window brought forward), and the
/// alert over its window.
fn alert_back(rig: &mut Rig, o: u64, old: usize, over: Option<usize>, back: Back, had: Had) -> Returned {
    alert_went(rig, o, old, over, back, had, true);
    let mut app = Program::connect(rig, "olo.test.app", false);
    let (doc, alert, other) = (app.surface(), app.surface(), app.surface());
    let doc_id = app.make(rig, doc);
    let other = if had == Had::Other {
        Some(app.make(rig, other))
    } else {
        rig.request_ok(Request::Activate { id: doc_id });
        assert_eq!(focused(rig), Some(doc_id), "the window back wasn't brought forward");
        None
    };
    app.begin_alert(rig, alert, Some(doc));
    let alert = app.drawn(rig, alert);
    let at = rig.state.space.element_location(&window(rig, alert)).map(|p| (p.x, p.y));
    Returned { at, put_back: window(rig, alert).meta().put_back.get(), alert, other, app }
}

/// Where the alert that went was moved to, away from where an alert
/// opens over its window.
const KEPT: (i32, i32) = (137, 151);

/// An alert over a window, opened as its program came back, takes only
/// the place of an alert of its title that was over that window. One
/// that was over no window, or over another, or of another title, was
/// another alert: this one opens over its window as a new alert does,
/// with the keyboard. (StyledEdit's alert over its document took the
/// place of the report about the whole run, over no window, and gave the
/// keyboard back to the document behind it, as the report hadn't had it;
/// kept from that, it took the place of the Header & Footer dialog that
/// had been over the document.)
#[test]
fn an_alert_over_a_window_coming_back_takes_no_other_alerts_place() {
    isolated("input_handler::touch_input_tests::raise_group_tests::an_alert_over_a_window_coming_back_takes_no_other_alerts_place", || {
        let mut rig = Rig::start();
        let mut other = Program::connect(&mut rig, "olo.test.other", false);
        let o = other.open(&mut rig);
        for (case, old, over) in [("over no window", 1, None), ("over another window", 1, Some(2)), ("over the same window, titled otherwise", 2, Some(0))] {
            let back = alert_back(&mut rig, o, old, over, Back::Alone, Had::Another);
            assert!(!back.put_back && back.at != Some(KEPT), "{case}: the alert was put back in the other alert's place, at {:?}", back.at);
            assert_eq!(focused(&rig), Some(back.alert), "{case}: the alert came up without the keyboard");
            back.app.quit(&mut rig);
        }
    });
}

/// An alert over a window, back with its program, is put back where it
/// was over that window, and keeps the keyboard it took as it came up
/// from that window, though it hadn't had it as it went: given back, the
/// keyboard went to the window behind its alert. So too after app_server
/// restarted, the window it was over found by its place in the file.
/// That holds when that window had the keyboard as app_server went (it
/// comes back with it, and gave it to the window behind the alert, at
/// once and again as another of the program's windows came back after
/// the alert), and when the program had come back once already, its
/// window not drawn yet as app_server saved its places (the alert's
/// place was saved as over a window gone). Another of the program's
/// windows that had the keyboard as app_server went keeps it as the
/// alert comes back.
#[test]
fn an_alert_back_over_its_window_keeps_its_place_and_the_keyboard() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::an_alert_back_over_its_window_keeps_its_place_and_the_keyboard",
        &[("WAYLAND_DISPLAY", "wayland-alert-back")],
        || {
            let mut rig = Rig::start();
            let mut other = Program::connect(&mut rig, "olo.test.other", false);
            let o = other.open(&mut rig);
            for (case, back, had) in [
                ("back on its own", Back::Alone, Had::Another),
                ("after a restart", Back::Restarted, Had::Another),
                ("after a restart, its window had the keyboard", Back::Restarted, Had::Its),
                ("after a restart, its window not drawn yet as the places were saved", Back::RestartedWhileHeld, Had::Another),
                ("after a restart, the program's other window had the keyboard", Back::Restarted, Had::Other),
            ] {
                let mut back = alert_back(&mut rig, o, 1, Some(0), back, had);
                assert!(back.put_back && back.at == Some(KEPT), "{case}: the alert wasn't put back where it was over its window, at {:?}", back.at);
                if had == Had::Other {
                    assert!(back.other.is_some() && focused(&rig) == back.other, "{case}: the window that had the keyboard didn't keep it, the alert or its window took it");
                } else {
                    assert_eq!(focused(&rig), Some(back.alert), "{case}: the alert gave the keyboard back to the window behind it");
                }
                if had == Had::Its {
                    // (The program's other window back after the alert.)
                    back.app.make(&mut rig, 2);
                    assert_eq!(focused(&rig), Some(back.alert), "{case}: the window back after the alert gave its keyboard to the window behind it");
                }
                back.app.quit(&mut rig);
            }
        },
    );
}

/// After app_server restarted, an alert over the window that had the
/// keyboard has the keyboard, in whatever order its program's windows
/// come back: an alert put back over its window but drawn before that
/// window, a new alert opened over that window, and another window drawn
/// before that window or begun before it and drawn after. Given back,
/// the keyboard went to the window behind the alert. A dialog that isn't
/// an alert leaves the keyboard in that window, as before.
#[test]
fn after_a_restart_an_alert_over_the_window_with_the_keyboard_keeps_it() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::after_a_restart_an_alert_over_the_window_with_the_keyboard_keeps_it",
        &[("WAYLAND_DISPLAY", "wayland-alert-kept")],
        || {
            let mut rig = Rig::start();
            let mut other = Program::connect(&mut rig, "olo.test.other", false);
            let o = other.open(&mut rig);

            let case = "the alert drawn before its window";
            alert_went(&mut rig, o, 1, Some(0), Back::Restarted, Had::Its, true);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, alert, later) = (app.surface(), app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin_alert(&mut rig, alert, Some(doc));
            app.draw(&mut rig, alert);
            let alert = app.drawn(&mut rig, alert);
            app.draw(&mut rig, doc);
            app.drawn(&mut rig, doc);
            let at = rig.state.space.element_location(&window(&rig, alert)).map(|p| (p.x, p.y));
            assert!(window(&rig, alert).meta().put_back.get() && at == Some(KEPT), "{case}: the alert wasn't put back where it was over its window, at {at:?}");
            assert_eq!(focused(&rig), Some(alert), "{case}: the window drawn after its alert took the keyboard from it");
            app.heard.hold = false;
            app.make(&mut rig, later);
            assert_eq!(focused(&rig), Some(alert), "{case}: the window back after the alert gave its keyboard to the window behind it");
            app.quit(&mut rig);

            let case = "a new alert over that window";
            alert_went(&mut rig, o, 1, Some(0), Back::Restarted, Had::Its, true);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, _, later, new) = (app.surface(), app.surface(), app.surface(), app.surface());
            let doc_id = app.make(&mut rig, doc);
            assert_eq!(focused(&rig), Some(doc_id), "{case}: the window that had the keyboard came back without it");
            app.begin_alert(&mut rig, new, Some(doc));
            let alert = app.drawn(&mut rig, new);
            assert_eq!(focused(&rig), Some(alert), "{case}: the new alert came up without the keyboard");
            app.make(&mut rig, later);
            assert_eq!(focused(&rig), Some(alert), "{case}: the window back after the new alert gave its keyboard to the window behind it");
            app.quit(&mut rig);

            for (case, had) in [("a window drawn between the alert and its window", Had::Its), ("a window drawn between the alert and its window, the keyboard in another program's", Had::Another)] {
                alert_went(&mut rig, o, 1, Some(0), Back::Restarted, had, true);
                let mut app = Program::connect(&mut rig, "olo.test.app", false);
                let (doc, alert, later) = (app.surface(), app.surface(), app.surface());
                app.heard.hold = true;
                app.begin(&mut rig, doc);
                app.begin_alert(&mut rig, alert, Some(doc));
                app.draw(&mut rig, alert);
                let alert = app.drawn(&mut rig, alert);
                app.begin(&mut rig, later);
                app.draw(&mut rig, later);
                app.drawn(&mut rig, later);
                app.draw(&mut rig, doc);
                app.drawn(&mut rig, doc);
                assert_eq!(focused(&rig), Some(alert), "{case}: its window took the keyboard from its alert");
                app.quit(&mut rig);
            }

            let case = "a window begun before its window draws, drawn after";
            alert_went(&mut rig, o, 1, Some(0), Back::Restarted, Had::Its, true);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, alert, later) = (app.surface(), app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin_alert(&mut rig, alert, Some(doc));
            app.draw(&mut rig, alert);
            let alert = app.drawn(&mut rig, alert);
            app.begin(&mut rig, later);
            app.draw(&mut rig, doc);
            app.drawn(&mut rig, doc);
            assert_eq!(focused(&rig), Some(alert), "{case}: the window that had the keyboard took it from its alert");
            app.draw(&mut rig, later);
            app.drawn(&mut rig, later);
            assert_eq!(focused(&rig), Some(alert), "{case}: the window drawn after gave its keyboard to the window behind the alert");
            app.quit(&mut rig);

            // A dialog that isn't an alert (a Find panel) leaves the
            // keyboard in the window it is over, as it had been.
            for (case, back) in [("a dialog that isn't an alert, after a restart", Back::Restarted), ("a dialog that isn't an alert, back on its own", Back::Alone)] {
                alert_went(&mut rig, o, 1, Some(0), back, Had::Its, false);
                let mut app = Program::connect(&mut rig, "olo.test.app", false);
                let (doc, dialog, later) = (app.surface(), app.surface(), app.surface());
                let doc_id = app.make(&mut rig, doc);
                assert_eq!(focused(&rig), Some(doc_id), "{case}: the window that had the keyboard came back without it");
                app.begin_child(&mut rig, dialog, Some(doc));
                let dialog = app.drawn(&mut rig, dialog);
                assert!(window(&rig, dialog).meta().put_back.get(), "{case}: the dialog wasn't put back where it was");
                assert_eq!(focused(&rig), Some(doc_id), "{case}: the dialog took the keyboard from the window it is over");
                app.make(&mut rig, later);
                assert_eq!(focused(&rig), Some(doc_id), "{case}: the window back after the dialog didn't give the keyboard back to the window that had it");
                app.quit(&mut rig);
            }
        },
    );
}

/// After app_server restarted, the keyboard given to the window that had
/// it goes to the front-most alert shown over that window once the
/// windows are stacked again, and never to an alert not drawn yet: two
/// alerts back over it in another order than they were stacked, and an
/// alert, or a second alert, begun over it but not drawn as another
/// window comes back, or begun over it and drawn after it. A second
/// alert drawn in front later takes the keyboard, over that window or
/// over the alert over it. Given to the alert behind, or to one not
/// shown, Return went to a window the person couldn't see answer.
#[test]
fn after_a_restart_the_front_alert_shown_over_the_window_takes_its_keyboard() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::after_a_restart_the_front_alert_shown_over_the_window_takes_its_keyboard",
        &[("WAYLAND_DISPLAY", "wayland-alert-front")],
        || {
            let mut rig = Rig::start();
            let mut other = Program::connect(&mut rig, "olo.test.other", false);
            let o = other.open(&mut rig);

            let case = "two alerts back in another order";
            went_over(&mut rig, &[true, true], Back::Restarted, None);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, a, b) = (app.surface(), app.surface(), app.surface());
            app.make(&mut rig, doc);
            app.begin_alert(&mut rig, b, Some(doc));
            let b = app.drawn(&mut rig, b);
            app.begin_alert(&mut rig, a, Some(doc));
            let a = app.drawn(&mut rig, a);
            assert!(depth(&rig, b) > depth(&rig, a), "{case}: the alert stacked over the other came back under it");
            assert_eq!(focused(&rig), Some(b), "{case}: the alert behind the other had the keyboard");
            app.quit(&mut rig);

            let case = "an alert not drawn yet";
            alert_went(&mut rig, o, 1, Some(0), Back::Restarted, Had::Its, true);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, alert, later) = (app.surface(), app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.draw(&mut rig, doc);
            let doc_id = app.drawn(&mut rig, doc);
            app.begin_alert(&mut rig, alert, Some(doc));
            app.begin(&mut rig, later);
            app.draw(&mut rig, later);
            app.drawn(&mut rig, later);
            assert_eq!(focused(&rig), Some(doc_id), "{case}: the window back gave the keyboard to an alert not shown");
            app.draw(&mut rig, alert);
            let alert = app.drawn(&mut rig, alert);
            assert_eq!(focused(&rig), Some(alert), "{case}: the alert drawn over the window with the keyboard didn't take it");
            app.quit(&mut rig);

            let case = "a second alert not drawn yet";
            alert_went(&mut rig, o, 1, Some(0), Back::Restarted, Had::Its, true);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, alert, later, second) = (app.surface(), app.surface(), app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.draw(&mut rig, doc);
            app.drawn(&mut rig, doc);
            app.begin_alert(&mut rig, alert, Some(doc));
            app.draw(&mut rig, alert);
            let alert = app.drawn(&mut rig, alert);
            assert_eq!(focused(&rig), Some(alert), "{case}: the alert back over the window with the keyboard didn't take it");
            app.begin_alert(&mut rig, second, Some(doc));
            app.begin(&mut rig, later);
            app.draw(&mut rig, later);
            app.drawn(&mut rig, later);
            assert_eq!(focused(&rig), Some(alert), "{case}: the window back gave the keyboard to an alert not shown");
            app.draw(&mut rig, second);
            let second = app.drawn(&mut rig, second);
            assert!(depth(&rig, second) > depth(&rig, alert), "{case}: the second alert drawn came up behind the first");
            assert_eq!(focused(&rig), Some(second), "{case}: the second alert, drawn in front, left the keyboard to the alert behind it");
            app.quit(&mut rig);

            let case = "a new alert over an alert over its window";
            alert_went(&mut rig, o, 1, Some(0), Back::Restarted, Had::Its, true);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, alert, later, second) = (app.surface(), app.surface(), app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.draw(&mut rig, doc);
            app.drawn(&mut rig, doc);
            app.begin_alert(&mut rig, alert, Some(doc));
            app.draw(&mut rig, alert);
            let alert_id = app.drawn(&mut rig, alert);
            assert_eq!(focused(&rig), Some(alert_id), "{case}: the alert back over the window with the keyboard didn't take it");
            app.begin_alert(&mut rig, second, Some(alert));
            app.begin(&mut rig, later);
            app.draw(&mut rig, later);
            app.drawn(&mut rig, later);
            assert_eq!(focused(&rig), Some(alert_id), "{case}: the window back gave the keyboard to an alert not shown");
            app.draw(&mut rig, second);
            let second = app.drawn(&mut rig, second);
            assert!(depth(&rig, second) > depth(&rig, alert_id), "{case}: the new alert came up behind the alert it is over");
            assert_eq!(focused(&rig), Some(second), "{case}: the new alert, drawn in front, left the keyboard to the alert behind it");
            app.quit(&mut rig);

            let case = "an alert drawn after its window";
            alert_went(&mut rig, o, 1, Some(0), Back::Restarted, Had::Its, true);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, alert) = (app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin_alert(&mut rig, alert, Some(doc));
            app.draw(&mut rig, doc);
            let doc_id = app.drawn(&mut rig, doc);
            assert_eq!(focused(&rig), Some(doc_id), "{case}: its window gave the keyboard to its alert not drawn yet");
            app.draw(&mut rig, alert);
            let alert = app.drawn(&mut rig, alert);
            assert_eq!(focused(&rig), Some(alert), "{case}: the alert drawn over the window with the keyboard didn't take it");
            app.quit(&mut rig);
        },
    );
}

/// After app_server restarted, a dialog that isn't an alert (a Find
/// panel) coming back before its window gives that window, or an alert
/// over it, the keyboard as the window comes back: it took the keyboard
/// only because it opened. A dialog its app opens as it starts, before
/// its window has shown, keeps it, as since 2026-11-25 (a dialog with a
/// grey tab looks dead); drawn after its window, it takes the keyboard
/// back from that window as it draws, as a parentless alert of its app
/// does, but not from another program the person went to meanwhile, nor
/// when it is put away out of sight with another window it moved to.
#[test]
fn after_a_restart_a_dialog_back_before_its_window_gives_it_the_keyboard() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::after_a_restart_a_dialog_back_before_its_window_gives_it_the_keyboard",
        &[("WAYLAND_DISPLAY", "wayland-dialog-back")],
        || {
            let mut rig = Rig::start();
            let mut other = Program::connect(&mut rig, "olo.test.other", false);
            let o = other.open(&mut rig);

            let case = "a dialog drawn between an alert and its window";
            went_over(&mut rig, &[true, false], Back::Restarted, None);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, alert, find) = (app.surface(), app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin_alert(&mut rig, alert, Some(doc));
            app.begin_child(&mut rig, find, Some(doc));
            app.draw(&mut rig, alert);
            let alert = app.drawn(&mut rig, alert);
            app.draw(&mut rig, find);
            app.drawn(&mut rig, find);
            app.draw(&mut rig, doc);
            app.drawn(&mut rig, doc);
            assert_eq!(focused(&rig), Some(alert), "{case}: the dialog kept the keyboard from the alert over its window");
            app.quit(&mut rig);

            let case = "a dialog drawn before its window";
            went_over(&mut rig, &[false], Back::Restarted, None);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, find) = (app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin_child(&mut rig, find, Some(doc));
            app.draw(&mut rig, find);
            app.drawn(&mut rig, find);
            app.draw(&mut rig, doc);
            let doc = app.drawn(&mut rig, doc);
            assert_eq!(focused(&rig), Some(doc), "{case}: the dialog kept the keyboard from its window");
            app.quit(&mut rig);

            let case = "a dialog opened as its app starts";
            went_over(&mut rig, &[], Back::Restarted, None);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, dialog) = (app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin_child(&mut rig, dialog, Some(doc));
            app.draw(&mut rig, dialog);
            app.draw(&mut rig, doc);
            app.drawn(&mut rig, doc);
            let dialog = app.drawn(&mut rig, dialog);
            assert!(!window(&rig, dialog).meta().put_back.get(), "{case}: the dialog was put back, so it isn't new");
            assert_eq!(focused(&rig), Some(dialog), "{case}: its window took the keyboard from the dialog");
            app.quit(&mut rig);

            let case = "a parentless alert opened as its app starts, drawn after its window";
            went_over(&mut rig, &[], Back::Restarted, None);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, alert) = (app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin_alert(&mut rig, alert, None);
            app.draw(&mut rig, doc);
            let doc_id = app.drawn(&mut rig, doc);
            assert_eq!(focused(&rig), Some(doc_id), "{case}: its window gave the keyboard to the alert not drawn yet");
            app.draw(&mut rig, alert);
            let alert = app.drawn(&mut rig, alert);
            assert_eq!(focused(&rig), Some(alert), "{case}: the alert didn't take the keyboard back as it drew");
            app.quit(&mut rig);

            let case = "a dialog opened as its app starts, drawn after its window";
            went_over(&mut rig, &[], Back::Restarted, None);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, dialog) = (app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin_child(&mut rig, dialog, Some(doc));
            app.draw(&mut rig, doc);
            let doc_id = app.drawn(&mut rig, doc);
            assert_eq!(focused(&rig), Some(doc_id), "{case}: its window gave the keyboard to the dialog not drawn yet");
            app.draw(&mut rig, dialog);
            let dialog = app.drawn(&mut rig, dialog);
            assert_eq!(focused(&rig), Some(dialog), "{case}: the dialog didn't take the keyboard back as it drew");
            app.quit(&mut rig);

            let case = "a dialog opened as its app starts, drawn after another program took the keyboard";
            went_over(&mut rig, &[], Back::Restarted, None);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, dialog) = (app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin_child(&mut rig, dialog, Some(doc));
            app.draw(&mut rig, doc);
            app.drawn(&mut rig, doc);
            rig.request_ok(Request::Activate { id: o });
            app.draw(&mut rig, dialog);
            let dialog = app.drawn(&mut rig, dialog);
            assert_eq!((top(&rig, 1), focused(&rig)), (vec![o], Some(o)), "{case}");
            assert!(active(&rig, o) && !active(&rig, dialog), "{case}");
            app.quit(&mut rig);

            let case = "a dialog opened as its app starts, put away with another window before it draws";
            went_over(&mut rig, &[], Back::Restarted, None);
            let mut app = Program::connect(&mut rig, "olo.test.app", false);
            let (doc, away, dialog) = (app.surface(), app.surface(), app.surface());
            app.heard.hold = true;
            app.begin(&mut rig, doc);
            app.begin(&mut rig, away);
            app.draw(&mut rig, away);
            let away_id = app.drawn(&mut rig, away);
            rig.request_ok(Request::MoveToWorkspace { id: away_id, index: 1, output: None });
            let dialog_id = app.begin_child(&mut rig, dialog, Some(doc));
            app.draw(&mut rig, doc);
            let doc_id = app.drawn(&mut rig, doc);
            assert_eq!(focused(&rig), Some(doc_id), "{case}: its window gave the keyboard to the dialog not drawn yet");
            app.entered(&mut rig);
            app.reparent(&mut rig, dialog, Some(away));
            app.draw(&mut rig, dialog);
            assert!(rig.state.space.element_location(&window(&rig, dialog_id)).is_none(), "{case}: the dialog wasn't put away with the window it is over");
            assert_eq!(focused(&rig), Some(doc_id), "{case}: the dialog put away with its window took the keyboard");
            assert!(!app.entered(&mut rig).contains(&dialog), "{case}: the dialog put away with its window was given the keyboard");
            app.quit(&mut rig);
        },
    );
}

/// An app's two alerts over its window, back on their own (the same
/// process on a new connection), the front one stacked over the other
/// again: it has the keyboard where the window had it, and the program
/// that had the keyboard keeps it. Handed back to the alert behind,
/// Return answered an alert the person couldn't see.
#[test]
fn two_alerts_back_on_their_own_give_the_keyboard_to_the_front_one() {
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::raise_group_tests::two_alerts_back_on_their_own_give_the_keyboard_to_the_front_one",
        &[("WAYLAND_DISPLAY", "wayland-alerts-alone")],
        || {
            let mut rig = Rig::start();
            let mut other = Program::connect(&mut rig, "olo.test.other", false);
            let o = other.open(&mut rig);
            for (case, bring) in [("two alerts back on their own, the keyboard in another program's", false), ("two alerts back on their own", true)] {
                went_over(&mut rig, &[true, true], Back::Alone, Some(o));
                let mut app = Program::connect(&mut rig, "olo.test.app", false);
                let (doc, a, b) = (app.surface(), app.surface(), app.surface());
                let doc_id = app.make(&mut rig, doc);
                if bring {
                    rig.request_ok(Request::Activate { id: doc_id });
                }
                app.begin_alert(&mut rig, a, Some(doc));
                let a = app.drawn(&mut rig, a);
                app.begin_alert(&mut rig, b, Some(doc));
                let b = app.drawn(&mut rig, b);
                assert!(depth(&rig, b) > depth(&rig, a), "{case}: the alert stacked over the other came back under it");
                if bring {
                    assert_eq!(focused(&rig), Some(b), "{case}: the alert behind the other had the keyboard");
                } else {
                    assert_eq!(focused(&rig), Some(o), "{case}: the alerts took the keyboard from the program that had it");
                }
                app.quit(&mut rig);
            }
        },
    );
}
