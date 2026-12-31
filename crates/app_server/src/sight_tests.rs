//! What a program watching whether a person sees its window
//! (`olo_surface_sight_v1`) hears, with live Wayland clients on the test
//! panels. Frames are drawn and presented by hand (`sight_drawn`, then
//! `confirm` with what the render drew, then `sight_presented`), as the
//! backends do; the tick's checks are `sight_tick`.

use std::{
    fs::File,
    os::{
        fd::{AsFd, AsRawFd},
        unix::{fs::FileExt, net::UnixStream},
    },
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::{
        element::{Id, RenderElementPresentationState, RenderElementState, RenderElementStates},
        utils::with_renderer_surface_state,
    },
    output::Output,
    reexports::wayland_server::Resource as _,
    wayland::compositor::{Barrier, CompositorHandler as _, add_blocker},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface},
};
use wayland_protocols::xdg::shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::{
    shell::WindowElement,
    state::ClientState,
    test_panels::{HANG_GUARD, HEIGHT, Rig, WIDTH, isolated, ready},
};

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod wire {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-surface-sight-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../interface/protocols/olo-surface-sight-v1.xml");
}

use wire::{
    olo_surface_sight_manager_v1::OloSurfaceSightManagerV1 as Manager,
    olo_surface_sight_v1::{self as sight, End, Hidden, OloSurfaceSightV1 as Sight},
};

/// Each test window's size.
const SIZE: (i32, i32) = (200, 150);

/// What a watch heard.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Heard {
    Shown { at: Duration, local: bool },
    Hidden(Hidden),
    Lost(Hidden),
    Checked { serial: u32, seen: bool, why: Hidden },
    Ended(End),
}

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    sights: Option<Manager>,
    configured: Option<u32>,
    defer_ack: bool,
    synced: usize,
    /// Each watch's events, by the watch's number, in order.
    heard: Vec<(usize, Heard)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_subcompositor" => c.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => c.shell = Some(registry.bind(name, version.min(3), qh, ())),
                "olo_surface_sight_manager_v1" => c.sights = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(_: &mut Self, shell: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
    fn event(c: &mut Self, xdg: &xdg_surface::XdgSurface, event: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            if !c.defer_ack {
                xdg.ack_configure(serial);
            }
            c.configured = Some(serial);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        c.synced += 1;
    }
}

impl Dispatch<Sight, usize> for Client {
    fn event(c: &mut Self, _: &Sight, event: sight::Event, n: &usize, _: &Connection, _: &QueueHandle<Self>) {
        fn known<T>(v: WEnum<T>) -> T {
            v.into_result().expect("a value the protocol names")
        }
        let heard = match event {
            sight::Event::Shown { tv_sec_hi, tv_sec_lo, tv_nsec, local } => Heard::Shown { at: Duration::new((u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo), tv_nsec), local: local == 1 },
            sight::Event::Hidden { why } => Heard::Hidden(known(why)),
            sight::Event::Lost { why } => Heard::Lost(known(why)),
            sight::Event::Checked { serial, seen, why } => Heard::Checked { serial, seen: seen == 1, why: known(why) },
            sight::Event::Ended { why } => Heard::Ended(known(why)),
        };
        c.heard.push((*n, heard));
    }
}

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Client: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore xdg_positioner::XdgPositioner);
delegate_noop!(Client: ignore xdg_popup::XdgPopup);
delegate_noop!(Client: ignore Manager);

/// A program with one window, on a Wayland connection of its own.
struct Program {
    connection: Connection,
    queue: EventQueue<Client>,
    client: Client,
    app_id: String,
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
    pool: wl_shm_pool::WlShmPool,
    _file: File,
    buffers: Vec<wl_buffer::WlBuffer>,
    watches: Vec<Sight>,
}

#[test]
fn a_menus_shadow_reaches_the_full_screen_next_door_without_taking_input() {
    use crate::focus::PointerFocusTarget;
    use smithay::{
        backend::renderer::{Color32F, element::Element, pixman::PixmanRenderer},
        utils::Point,
        wayland::shell::xdg::XdgShellHandler,
    };

    isolated("input_handler::sight_tests::a_menus_shadow_reaches_the_full_screen_next_door_without_taking_input", || {
        let mut rig = Rig::start();
        let mut app = super::touch_input_tests::Window::on_panel(&mut rig, 0, false);
        let full = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        rig.state.fullscreen_request(full.0.toplevel().unwrap().clone(), None);
        app.follow_sizes(&mut rig);
        let mut other = Program::open(&mut rig, "olo.test.beside", (WIDTH + 1, 80));
        let window = other.window(&rig);
        rig.request_ok(olo_protocol::Request::Activate { id: window.id() });
        let _menu = other.open_menu(&mut rig, (0, 25));
        rig.state.space.refresh();
        let at = rig.state.space.element_location(&window).unwrap();
        let menu = window.menu_rects(at)[0];
        assert_eq!(menu.loc.x, WIDTH + 1);
        assert_eq!(crate::shell::shown_fullscreen(&rig.state.space, &rig.panels[0]), Some(full.clone()));
        let point = Point::from((WIDTH - 1, menu.loc.y + menu.size.h / 2));
        let target = rig.state.surface_under((f64::from(point.x), f64::from(point.y)).into());
        assert!(matches!(target, Some((PointerFocusTarget::WlSurface(s), _)) if full.wl_surface().as_deref() == Some(&s)));
        let mut renderer = PixmanRenderer::new().unwrap();
        let (drawn, _) = crate::render::output_elements(&rig.panels[0], &rig.state.space, [], &mut renderer, None, Color32F::BLACK, false);
        let over = drawn.iter().filter(|e| e.geometry(1.0.into()).contains(point)).count();
        assert_eq!(over, 2, "the shadow and the full-screen window under it");
    });
}

#[test]
fn a_popup_over_another_window_in_front_of_full_screen_gets_the_click() {
    use crate::focus::PointerFocusTarget;
    use olo_protocol::SyntheticEvent::{Button, Move};
    use smithay::{
        backend::renderer::{Color32F, element::Element, pixman::PixmanRenderer},
        desktop::PopupManager,
    };

    isolated("input_handler::sight_tests::a_popup_over_another_window_in_front_of_full_screen_gets_the_click", || {
        let mut rig = Rig::start();
        let mut app = super::touch_input_tests::Window::on_panel(&mut rig, 0, false);
        app.go_fullscreen(&mut rig);
        app.follow_sizes(&mut rig);
        let mut back = Program::open(&mut rig, "olo.test.back", (60, 60));
        let owner = back.window(&rig);
        rig.state.focus_window(&owner);
        let front = Program::open(&mut rig, "olo.test.front", (200, 60));
        let top = front.window(&rig);
        rig.state.focus_window(&top);

        // The back window opens a popup without grabbing the pointer.
        // It covers part of the front window, which keeps the keyboard.
        let menu = back.open_menu(&mut rig, (155, 30));
        // A child draws part of the popup and takes input at its own origin.
        let qh = back.queue.handle();
        let child = back.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let sub = back.client.subcompositor.as_ref().unwrap().get_subsurface(&child, &menu.surface, &qh, ());
        sub.set_position(8, 24);
        let buffer = back.pool.create_buffer(0, 20, 12, SIZE.0 * 4, wl_shm::Format::Xrgb8888, &qh, ());
        child.attach(Some(&buffer), 0, 0);
        child.commit();
        menu.surface.commit();
        back.sync(&mut rig);
        rig.state.space.refresh();
        assert!(crate::shell::shown_fullscreen(&rig.state.space, &rig.panels[0]).is_some());
        assert_eq!(rig.state.focused_window(), Some(top.clone()));
        let root = owner.wl_surface().unwrap();
        let (popup, _) = PopupManager::popups_for_surface(&root).next().unwrap();
        let menu_id = Id::from_wayland_resource(popup.wl_surface());
        let child_id = Id::from_wayland_resource(&smithay::wayland::compositor::get_children(popup.wl_surface()).pop().unwrap());
        let top_id = Id::from_wayland_resource(&*top.wl_surface().unwrap());
        let mut renderer = PixmanRenderer::new().unwrap();
        let (drawn, _) = crate::render::output_elements(&rig.panels[0], &rig.state.space, [], &mut renderer, None, Color32F::BLACK, false);
        for (y, expected, origin) in [(75, &top_id, (200., 60.)), (105, &menu_id, (215., 90.)), (120, &child_id, (223., 114.))] {
            let visible = drawn.iter().find(|e| e.geometry(1.0.into()).contains((230, y))).unwrap();
            assert_eq!(visible.id(), expected);
            let (PointerFocusTarget::WlSurface(hit), at) = rig.state.surface_under((230., f64::from(y)).into()).unwrap() else { panic!("expected a client surface") };
            assert_eq!(&Id::from_wayland_resource(&hit), expected);
            assert_eq!((at.x, at.y), origin);
        }

        let button = |pressed| Button { button: 0x110, pressed };
        for event in [Move { x: 230., y: 105. }, button(true), button(false)] {
            assert!(rig.state.synthetic_input(event));
        }
        assert_eq!(rig.state.focused_window(), Some(owner));
    });
}

#[test]
fn unmapping_the_window_of_a_focused_popup_lets_go_of_its_grab() {
    use crate::focus::{KeyboardFocusTarget, WaylandFocus};
    use smithay::{
        desktop::{PopupKeyboardGrab, PopupManager, PopupPointerGrab},
        input::pointer::Focus,
    };

    isolated("input_handler::sight_tests::unmapping_the_window_of_a_focused_popup_lets_go_of_its_grab", || {
        let mut rig = Rig::start();
        let next = Program::open(&mut rig, "olo.test.unmap-next", (0, 0));
        let mut back = Program::open(&mut rig, "olo.test.unmap-back", (0, 0));
        let mut owner = Program::open(&mut rig, "olo.test.unmap-owner", (0, 0));
        let next_window = next.window(&rig);
        let owner_window = owner.window(&rig);
        let _menu = owner.open_menu(&mut rig, (15, 15));
        let root = owner_window.wl_surface().unwrap();
        let (popup, _) = PopupManager::popups_for_surface(&root).next().unwrap();
        let seat = rig.state.seat.clone();
        let keyboard = seat.get_keyboard().unwrap();
        let pointer = seat.get_pointer().unwrap();
        rig.state.focus_window(&next_window);
        assert_eq!(rig.state.focused_window(), Some(next_window.clone()));
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let root_focus = KeyboardFocusTarget::from(owner_window.clone());
        let grab = rig.state.popups.grab_popup(root_focus, popup.clone(), &seat, serial).unwrap();
        rig.state.menus.begun(keyboard.current_focus());
        keyboard.set_focus(&mut rig.state, grab.current_grab(), serial);
        keyboard.set_grab(&mut rig.state, PopupKeyboardGrab::new(&grab), serial);
        pointer.set_grab(&mut rig.state, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        rig.state.popup_grab = Some(grab);
        assert_eq!(keyboard.current_focus().and_then(|focus| focus.wl_surface().map(|s| s.into_owned())).as_ref(), Some(popup.wl_surface()));

        back.surface.attach(None, 0, 0);
        back.surface.commit();
        back.sync(&mut rig);
        assert!(keyboard.is_grabbed() && pointer.is_grabbed(), "unmapping another window ended the menu's grab");
        assert_eq!(keyboard.current_focus().and_then(|focus| focus.wl_surface().map(|s| s.into_owned())).as_ref(), Some(popup.wl_surface()));

        owner.surface.attach(None, 0, 0);
        owner.surface.commit();
        owner.sync(&mut rig);
        assert!(owner_window.meta().no_buffer.get());
        assert!(!keyboard.is_grabbed() && !pointer.is_grabbed() && rig.state.popup_grab.is_none(), "the menu kept its grab after its window unmapped");
        assert_eq!(rig.state.focused_window(), Some(next_window));
    });
}

impl Program {
    /// Its window `app_id`, drawn, at `at` on the panels.
    fn open(rig: &mut Rig, app_id: &str, at: (i32, i32)) -> Self {
        let (server, peer) = UnixStream::pair().unwrap();
        rig.state.display_handle.insert_client(server, std::sync::Arc::new(ClientState::default())).unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let _registry = connection.display().get_registry(&qh, ());
        roundtrip(rig, &connection, &mut queue, &mut client);
        assert!(client.sights.is_some(), "app_server offers olo_surface_sight_manager_v1");
        let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = client.shell.as_ref().unwrap().get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_app_id(app_id.into());
        surface.commit();
        let file = tempfile::tempfile().unwrap();
        let bytes = SIZE.0 * SIZE.1 * 4;
        file.write_all_at(&vec![0x80; bytes as usize], 0).unwrap();
        let pool = client.shm.as_ref().unwrap().create_pool(file.as_fd(), bytes, &qh, ());
        let mut program = Program { connection, queue, client, app_id: app_id.into(), surface, xdg, toplevel, pool, _file: file, buffers: Vec::new(), watches: Vec::new() };
        program.sync(rig);
        assert!(program.client.configured.take().is_some(), "the window's first configure");
        program.draw(rig);
        let w = program.window(rig);
        w.meta().placed.set(true);
        rig.state.space.map_element(w, at, false);
        program
    }

    fn sync(&mut self, rig: &mut Rig) {
        roundtrip(rig, &self.connection, &mut self.queue, &mut self.client);
    }

    /// Its window, shown or parked.
    fn window(&self, rig: &Rig) -> WindowElement {
        rig.state.all_windows().into_iter().find(|w| w.app_id() == self.app_id && w.content_size().w > 0).expect("the program's window is mapped")
    }

    /// A new picture, committed: the commit after a mark.
    fn draw(&mut self, rig: &mut Rig) {
        let buffer = self.pool.create_buffer(0, SIZE.0, SIZE.1, SIZE.0 * 4, wl_shm::Format::Xrgb8888, &self.queue.handle(), ());
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage_buffer(0, 0, SIZE.0, SIZE.1);
        self.surface.commit();
        self.buffers.push(buffer);
        self.sync(rig);
    }

    /// A watch of `surface` (its window's, without one), by number.
    fn watch_surface(&mut self, rig: &mut Rig, surface: &wl_surface::WlSurface) -> usize {
        let n = self.watches.len();
        let watch = self.client.sights.as_ref().unwrap().get_sight(surface, &self.queue.handle(), n);
        self.watches.push(watch);
        self.sync(rig);
        n
    }

    fn watch(&mut self, rig: &mut Rig) -> usize {
        let surface = self.surface.clone();
        self.watch_surface(rig, &surface)
    }

    fn mark(&mut self, rig: &mut Rig, n: usize) {
        self.watches[n].mark();
        self.sync(rig);
    }

    /// Watch `n`'s answer to a check.
    fn check(&mut self, rig: &mut Rig, n: usize, serial: u32) -> Heard {
        self.watches[n].check(serial);
        self.sync(rig);
        match self.client.heard.pop() {
            Some((m, answer @ Heard::Checked { serial: s, .. })) if m == n && s == serial => answer,
            other => panic!("check {serial} of watch {n} was answered with {other:?}"),
        }
    }

    /// What its watches heard since last asked.
    fn heard(&mut self, rig: &mut Rig) -> Vec<(usize, Heard)> {
        self.sync(rig);
        std::mem::take(&mut self.client.heard)
    }

    /// A 50 × 50 menu (an xdg_popup) on its window, drawn, its top left
    /// at `at` from the window's.
    fn open_menu(&mut self, rig: &mut Rig, at: (i32, i32)) -> Menu {
        let menu = self.place_menu(None, at, None);
        self.configure_menu(rig, &menu);
        self.draw_menu(rig, &menu);
        menu
    }

    /// Ask for the menu's position without committing its surface yet.
    fn place_menu(&self, parent: Option<&Menu>, at: (i32, i32), adjustment: Option<xdg_positioner::ConstraintAdjustment>) -> Menu {
        self.position_menu(parent, |positioner| {
            positioner.set_anchor_rect(0, 0, 1, 1);
            positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
            positioner.set_offset(at.0, at.1);
            if let Some(adjustment) = adjustment {
                positioner.set_constraint_adjustment(adjustment);
            }
        })
    }

    fn position_menu(&self, parent: Option<&Menu>, place: impl FnOnce(&xdg_positioner::XdgPositioner)) -> Menu {
        let qh = self.queue.handle();
        let shell = self.client.shell.as_ref().unwrap();
        let positioner = shell.create_positioner(&qh, ());
        positioner.set_size(50, 50);
        positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
        place(&positioner);
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = shell.get_xdg_surface(&surface, &qh, ());
        let popup = xdg.get_popup(Some(parent.map_or(&self.xdg, |menu| &menu.xdg)), &positioner, &qh, ());
        positioner.destroy();
        Menu { surface, xdg, popup }
    }

    fn configure_menu(&mut self, rig: &mut Rig, menu: &Menu) {
        menu.surface.commit();
        self.sync(rig);
    }

    fn draw_menu(&mut self, rig: &mut Rig, menu: &Menu) {
        let buffer = self.pool.create_buffer(0, 50, 50, SIZE.0 * 4, wl_shm::Format::Xrgb8888, &self.queue.handle(), ());
        menu.surface.attach(Some(&buffer), 0, 0);
        menu.surface.damage_buffer(0, 0, 50, 50);
        menu.surface.commit();
        self.buffers.push(buffer);
        self.sync(rig);
    }
}

/// A menu a program opened (`Program::open_menu`).
struct Menu {
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    popup: xdg_popup::XdgPopup,
}

impl Menu {
    fn close(self, program: &mut Program, rig: &mut Rig) {
        self.popup.destroy();
        self.xdg.destroy();
        self.surface.destroy();
        program.sync(rig);
    }
}

fn roundtrip(rig: &mut Rig, connection: &Connection, queue: &mut EventQueue<Client>, client: &mut Client) {
    let before = client.synced;
    let _callback = connection.display().sync(&queue.handle(), ());
    let deadline = Instant::now() + HANG_GUARD;
    while client.synced == before {
        queue.flush().unwrap();
        rig.step();
        if let Some(guard) = queue.prepare_read()
            && ready(guard.connection_fd().as_raw_fd(), 0)
        {
            guard.read().unwrap();
        }
        queue.dispatch_pending(client).unwrap();
        assert!(Instant::now() < deadline, "hit the Wayland round-trip hang guard");
    }
}

/// A frame drawn for `output` and presented at `at`, as a display does,
/// with every window shown drawn into it.
fn frame(rig: &mut Rig, output: &Output, at: Duration) {
    frame_without(rig, output, at, None);
}

/// The same, but for `left_out`, which its render didn't draw.
fn frame_without(rig: &mut Rig, output: &Output, at: Duration, left_out: Option<&WindowElement>) {
    let mut states = RenderElementStates::default();
    for w in rig.state.space.elements().filter(|w| Some(*w) != left_out) {
        let drawn = RenderElementState { visible_area: 1, presentation_state: RenderElementPresentationState::Rendering { reason: None }, needs_capture: false };
        states.states.insert(Id::from_wayland_resource(&*w.wl_surface().unwrap()), drawn);
    }
    let mut drawn = rig.state.sight_drawn(output);
    drawn.confirm(&states);
    rig.state.sight_presented(drawn, at);
}

/// A presentation time past 2³² seconds, so both halves of its seconds
/// are carried.
fn at(n: u64) -> Duration {
    Duration::new((7 << 32) + n, 250 + n as u32)
}

fn not_seen(serial: u32, why: Hidden) -> Heard {
    Heard::Checked { serial, seen: false, why }
}

#[test]
fn a_workspace_slide_breaks_sight_only_on_its_own_display() {
    use olo_protocol::SyntheticEvent as S;

    isolated("input_handler::sight_tests::a_workspace_slide_breaks_sight_only_on_its_own_display", || {
        let mut rig = Rig::start();
        let [left, right] = rig.panels.clone();
        let mut amber = Program::open(&mut rig, "olo.test.amber", (100, 100));
        let mut blue = Program::open(&mut rig, "olo.test.blue", (WIDTH + 100, 100));
        let a = amber.watch(&mut rig);
        let b = blue.watch(&mut rig);
        amber.mark(&mut rig, a);
        blue.mark(&mut rig, b);
        amber.draw(&mut rig);
        blue.draw(&mut rig);
        frame(&mut rig, &left, at(1));
        frame(&mut rig, &right, at(1));
        let shown = Heard::Shown { at: at(1), local: true };
        assert_eq!(amber.heard(&mut rig), [(a, shown)]);
        assert_eq!(blue.heard(&mut rig), [(b, shown)]);

        // A quarter of the left display clips amber but leaves part of it
        // in the frame. A check can arrive before that frame is presented.
        rig.state.synthetic_input(S::Move { x: 150.0, y: 150.0 });
        rig.state.synthetic_input(S::SwipeBegin { fingers: 4 });
        rig.state.synthetic_input(S::SwipeMove { dx: -crate::swipe::WORKSPACE_TRAVEL / 4.0, dy: 0.0, ms: None });
        assert_eq!(amber.check(&mut rig, a, 1), not_seen(1, Hidden::OffScreen));
        let new = amber.watch(&mut rig);
        amber.mark(&mut rig, new);
        amber.draw(&mut rig);
        frame(&mut rig, &left, at(2));
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Lost(Hidden::OffScreen)), (new, Heard::Hidden(Hidden::OffScreen))]);

        // Keep presenting both displays while the workspace springs back.
        rig.state.synthetic_input(S::SwipeEnd { cancelled: true, ms: None });
        frame(&mut rig, &left, at(3));
        frame(&mut rig, &right, at(3));
        assert_eq!(amber.heard(&mut rig), []);
        assert_eq!(blue.heard(&mut rig), []);
        assert_eq!(blue.check(&mut rig, b, 2), Heard::Checked { serial: 2, seen: true, why: Hidden::NoWindow });

        // Complete the slide as slide_tick does, without waiting for a timer.
        // The first unobstructed frame starts only the waiting watch.
        crate::swipe::end_slide(&left.name());
        frame(&mut rig, &left, at(4));
        assert_eq!(amber.heard(&mut rig), [(new, Heard::Shown { at: at(4), local: true })]);
        assert_eq!(amber.check(&mut rig, a, 3), not_seen(3, Hidden::OffScreen));
        amber.mark(&mut rig, a);
        amber.draw(&mut rig);
        frame(&mut rig, &left, at(5));
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Shown { at: at(5), local: true })]);

        // App Overview covers both displays, even the one with no
        // matching windows. A thumbnail never counts as a visible camera.
        rig.state.open_app_overview("olo.test.amber".into());
        assert_eq!(amber.check(&mut rig, a, 4), not_seen(4, Hidden::Overlay));
        assert_eq!(blue.check(&mut rig, b, 5), not_seen(5, Hidden::Overlay));
    });
}

#[test]
fn a_watch_is_shown_its_marked_commit_seen_and_loses_it_once_at_any_break() {
    isolated("input_handler::sight_tests::a_watch_is_shown_its_marked_commit_seen_and_loses_it_once_at_any_break", || {
        let mut rig = Rig::start();
        let mut amber = Program::open(&mut rig, "olo.test.amber", (100, 100));
        let mut blue = Program::open(&mut rig, "olo.test.blue", (WIDTH + 100, 100));
        let (panel, home) = (rig.panels[0].clone(), (100, 100));
        let window = amber.window(&rig);
        let cover = |rig: &mut Rig, blue: &Program, over: bool| {
            let at = if over { (150, 120) } else { (WIDTH + 100, 100) };
            rig.state.space.map_element(blue.window(rig), at, true);
        };
        let a = amber.watch(&mut rig);
        let mut t = 0;
        let mut next = || {
            t += 1;
            at(t)
        };

        // A picture sent before the mark, held for its fence (as a
        // dmabuf's is) until after it: marked and seen, but neither the
        // frame before it lands nor the one after holds what was marked,
        // so it isn't shown, and a check says so.
        let surface = window.wl_surface().unwrap().into_owned();
        let commit = || with_renderer_surface_state(&surface, |s| s.current_commit());
        let fence = Barrier::new(false);
        add_blocker(&surface, fence.clone());
        amber.draw(&mut rig);
        let held = commit();
        amber.mark(&mut rig, a);
        frame(&mut rig, &panel, next());
        fence.signal();
        let dh = rig.state.display_handle.clone();
        rig.state.client_compositor_state(&surface.client().unwrap()).blocker_cleared(&mut rig.state, &dh);
        assert_ne!(commit(), held, "the held picture lands after the mark");
        frame(&mut rig, &panel, next());
        assert_eq!(amber.heard(&mut rig), []);
        assert_eq!(amber.check(&mut rig, a, 1), not_seen(1, Hidden::NoWindow));
        // Drawn under another program's window: hidden, once, never shown.
        cover(&mut rig, &blue, true);
        amber.draw(&mut rig);
        frame(&mut rig, &panel, next());
        frame(&mut rig, &panel, next());
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Hidden(Hidden::Covered))]);
        assert_eq!(amber.check(&mut rig, a, 2), not_seen(2, Hidden::NoWindow));
        // Uncovered, in a frame whose render left it out: not drawn.
        cover(&mut rig, &blue, false);
        frame_without(&mut rig, &panel, next(), Some(&window));
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Hidden(Hidden::NotDrawn))]);
        // The next frame presents it: shown, at that frame's time, on one
        // of the computer's own screens.
        let shown = next();
        frame(&mut rig, &panel, shown);
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Shown { at: shown, local: true })]);
        assert_eq!(amber.check(&mut rig, a, 3), Heard::Checked { serial: 3, seen: true, why: Hidden::NoWindow });

        // Each break: a check answers not seen at once, lost comes with
        // the next frame or tick and only once, and a check after says
        // not seen even with the window seen again. A new mark starts
        // over.
        type Change = fn(&mut Rig, &WindowElement, &Program, bool);
        let breaks: [(Hidden, Change, bool); 4] = [
            (Hidden::Covered, |rig, _, blue, on| rig.state.space.map_element(blue.window(rig), if on { (150, 120) } else { (WIDTH + 100, 100) }, true), true),
            (Hidden::OffScreen, |rig, w, _, on| rig.state.space.map_element(w.clone(), if on { (WIDTH - 150, 100) } else { (100, 100) }, false), true),
            (
                Hidden::Minimized,
                |rig, w, _, on| {
                    if on {
                        rig.state.minimize(w);
                    } else {
                        rig.state.restore_window(w);
                        rig.state.space.map_element(w.clone(), (100, 100), true);
                    }
                },
                true,
            ),
            (Hidden::ScreenOff, |rig, _, _, on| {
                rig.state.set_output_on(&rig.panels[0].clone(), !on);
            }, false),
        ];
        let mut serial = 3;
        for (why, change, by_frame) in breaks {
            change(&mut rig, &window, &blue, true);
            serial += 1;
            assert_eq!(amber.check(&mut rig, a, serial), not_seen(serial, why), "checked while {why:?}");
            for _ in 0..2 {
                if by_frame {
                    frame(&mut rig, &panel, next());
                }
                rig.state.sight_tick();
            }
            assert_eq!(amber.heard(&mut rig), [(a, Heard::Lost(why))]);
            change(&mut rig, &window, &blue, false);
            frame(&mut rig, &panel, next());
            serial += 1;
            assert_eq!(amber.check(&mut rig, a, serial), not_seen(serial, why), "checked when seen again after {why:?}");
            assert_eq!(amber.heard(&mut rig), []);
            amber.mark(&mut rig, a);
            amber.draw(&mut rig);
            let shown = next();
            frame(&mut rig, &panel, shown);
            assert_eq!(amber.heard(&mut rig), [(a, Heard::Shown { at: shown, local: true })], "shown again after {why:?}");
        }

        // Switched off and on again with no tick between: lost all the
        // same.
        rig.state.set_output_on(&panel, false);
        rig.state.set_output_on(&panel, true);
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Lost(Hidden::ScreenOff))]);
        amber.mark(&mut rig, a);
        amber.draw(&mut rig);
        frame(&mut rig, &panel, next());
        assert!(matches!(amber.heard(&mut rig)[..], [(_, Heard::Shown { .. })]));

        // Shown on the panel, moved to a monitor and back before the
        // monitor drew: the panel's frame without it in between loses it,
        // and back on the panel it isn't shown again, nor seen at a check.
        let monitor = rig.attach("HDMI-A-1");
        let there = rig.state.space.output_geometry(&monitor).unwrap().loc;
        let on_monitor = (there.x + 20, there.y + 20);
        rig.state.space.map_element(window.clone(), on_monitor, false);
        frame(&mut rig, &panel, next());
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Lost(Hidden::Moved))]);
        rig.state.space.map_element(window.clone(), home, false);
        frame(&mut rig, &panel, next());
        assert_eq!(amber.heard(&mut rig), []);
        assert_eq!(amber.check(&mut rig, a, 89), not_seen(89, Hidden::Moved));

        // Shown on the panel, then moved to the monitor: a check says
        // moved before any frame there, and the first frame there loses
        // it.
        amber.mark(&mut rig, a);
        amber.draw(&mut rig);
        frame(&mut rig, &panel, next());
        assert!(matches!(amber.heard(&mut rig)[..], [(_, Heard::Shown { .. })]));
        rig.state.space.map_element(window.clone(), on_monitor, false);
        assert_eq!(amber.check(&mut rig, a, 90), not_seen(90, Hidden::Moved));
        frame(&mut rig, &monitor, next());
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Lost(Hidden::Moved))]);

        // Shown on the monitor, which is then unplugged: disconnected at
        // the next tick, wherever the window went.
        amber.mark(&mut rig, a);
        amber.draw(&mut rig);
        let shown = next();
        frame(&mut rig, &monitor, shown);
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Shown { at: shown, local: true })]);
        rig.state.plug_display("HDMI-A-1", false).unwrap();
        rig.state.sight_tick();
        rig.state.sight_tick();
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Lost(Hidden::Disconnected))]);

        // Locked while shown: lost as it locks, before any tick or frame.
        rig.state.space.map_element(window.clone(), home, false);
        amber.mark(&mut rig, a);
        amber.draw(&mut rig);
        frame(&mut rig, &panel, next());
        assert!(matches!(amber.heard(&mut rig)[..], [(_, Heard::Shown { .. })]));
        rig.state.lock_screen();
        assert_eq!(amber.check(&mut rig, a, 100), not_seen(100, Hidden::Locked));
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Lost(Hidden::Locked))]);

        // The surface destroyed: the watch ends, once.
        amber.toplevel.destroy();
        amber.xdg.destroy();
        amber.surface.destroy();
        amber.sync(&mut rig);
        rig.state.sight_tick();
        rig.state.sight_tick();
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Ended(End::SurfaceGone))]);
        assert_eq!(blue.heard(&mut rig), [], "another program's watchless window heard something");
    });
}

#[test]
fn a_third_menu_does_not_cover_the_first_after_move_flips_left() {
    isolated("input_handler::sight_tests::a_third_menu_does_not_cover_the_first_after_move_flips_left", || {
        use xdg_positioner::ConstraintAdjustment as Adjust;
        let mut rig = Rig::start();
        let mut app = Program::open(&mut rig, "olo.test.menus", (WIDTH - SIZE.0, 100));
        let first = app.open_menu(&mut rig, (SIZE.0 - 75, 0));
        let submenu = |app: &mut Program, rig: &mut Rig, parent: &Menu, adjustment| {
            let menu = app.position_menu(Some(parent), |positioner| {
                positioner.set_anchor_rect(1, 20, 46, 20);
                positioner.set_anchor(xdg_positioner::Anchor::TopRight);
                positioner.set_constraint_adjustment(adjustment);
            });
            app.configure_menu(rig, &menu);
            app.draw_menu(rig, &menu);
            menu
        };
        let flip = Adjust::FlipX | Adjust::FlipY | Adjust::SlideX | Adjust::SlideY;
        let moves = submenu(&mut app, &mut rig, &first, flip);
        let mut third = |adjustment| {
            let screens = submenu(&mut app, &mut rig, &moves, adjustment);
            let mut menus = rig.state.window_infos_with_frames().remove(0).popups;
            menus.sort_by_key(|m| m.y);
            let [first, moves, screens_at] = &menus[..] else { panic!("{menus:?}") };
            assert!(moves.x < first.x, "Move must open to the left near the right edge");
            assert!(screens_at.y < first.y + first.height, "the third menu reaches the last row");
            screens.close(&mut app, &mut rig);
            screens_at.x - moves.x
        };
        assert!(third(Adjust::SlideX) > 0, "a popup that forbids flipping must keep its requested side");
        assert!(third(flip) < 0, "Agent Screen covered the first menu instead of continuing to the left");
    });
}

#[test]
fn a_submenu_follows_the_parent_configure_it_names() {
    isolated("input_handler::sight_tests::a_submenu_follows_the_parent_configure_it_names", || {
        use xdg_positioner::{Anchor, ConstraintAdjustment, Gravity};

        let mut rig = Rig::start();
        let mut app = Program::open(&mut rig, "olo.test.menus", (100, HEIGHT - 160));
        enum Parent {
            Committed,
            NoHint,
            Stale,
            Acknowledged,
            Sent,
        }
        let mut bottom = |order| {
            let parent = app.open_menu(&mut rig, (0, 0));
            let original = app.client.configured.take().unwrap();
            let top = rig.state.window_infos_with_frames()[0].popups[0].y;
            // The new parent fits. Its submenu needs to slide up by 20 points.
            let position = app.client.shell.as_ref().unwrap().create_positioner(&app.queue.handle(), ());
            position.set_size(50, 50);
            position.set_anchor_rect(0, 0, 1, 1);
            position.set_anchor(Anchor::TopLeft);
            position.set_gravity(Gravity::BottomRight);
            position.set_offset(0, HEIGHT - top - 70);
            parent.popup.reposition(&position, 1);
            position.destroy();
            app.client.defer_ack = matches!(order, Parent::Sent);
            app.sync(&mut rig);
            app.client.defer_ack = false;
            let moved = app.client.configured.take().unwrap();
            assert_ne!(original, moved);
            if matches!(order, Parent::Committed) {
                app.draw_menu(&mut rig, &parent);
            }
            let child = app.position_menu(Some(&parent), |p| {
                p.set_anchor_rect(0, 0, 1, 1);
                p.set_anchor(Anchor::TopLeft);
                p.set_offset(50, 40);
                p.set_constraint_adjustment(ConstraintAdjustment::SlideY);
                p.set_parent_size(50, 50);
                match order {
                    Parent::NoHint | Parent::Committed => {}
                    Parent::Stale => p.set_parent_configure(original),
                    Parent::Acknowledged | Parent::Sent => p.set_parent_configure(moved),
                }
            });
            app.configure_menu(&mut rig, &child);
            if matches!(order, Parent::Sent) {
                parent.xdg.ack_configure(moved);
            }
            if matches!(order, Parent::Sent | Parent::Acknowledged) {
                app.draw_menu(&mut rig, &parent);
            }
            app.draw_menu(&mut rig, &child);
            let menus = rig.state.window_infos_with_frames().remove(0).popups;
            let last = menus.iter().max_by_key(|m| m.x).unwrap();
            child.close(&mut app, &mut rig);
            parent.close(&mut app, &mut rig);
            (last.y + last.height, top + 90)
        };
        assert_eq!(bottom(Parent::Committed).0, HEIGHT);
        for order in [Parent::NoHint, Parent::Stale] {
            let (actual, unmoved) = bottom(order);
            assert_eq!(actual, unmoved, "the parent is still at its original position");
        }
        assert_eq!([bottom(Parent::Acknowledged).0, bottom(Parent::Sent).0], [HEIGHT; 2]);
    });
}

#[test]
fn a_submenu_opened_before_its_parent_draws_stays_on_screen() {
    isolated("input_handler::sight_tests::a_submenu_opened_before_its_parent_draws_stays_on_screen", || {
        let mut rig = Rig::start();
        let mut app = Program::open(&mut rig, "olo.test.menus", (100, HEIGHT - 160));
        let view = app.open_menu(&mut rig, (0, 50));
        // A shortcut opens Terminal and Colors together. With the pointer,
        // Terminal has already drawn when the pointer reaches Colors.
        enum Parent {
            Drawn,
            Configured,
            Uncommitted,
        }
        let mut bottom = |parent| {
            let terminal = app.place_menu(Some(&view), (50, 40), None);
            if !matches!(parent, Parent::Uncommitted) {
                app.configure_menu(&mut rig, &terminal);
            }
            if matches!(parent, Parent::Drawn) {
                app.draw_menu(&mut rig, &terminal);
            }
            let colors = app.place_menu(Some(&terminal), (50, 40), Some(xdg_positioner::ConstraintAdjustment::SlideY));
            if matches!(parent, Parent::Uncommitted) {
                app.configure_menu(&mut rig, &terminal);
            }
            app.configure_menu(&mut rig, &colors);
            if !matches!(parent, Parent::Drawn) {
                app.draw_menu(&mut rig, &terminal);
            }
            app.draw_menu(&mut rig, &colors);
            let windows = rig.state.window_infos_with_frames();
            let menus = &windows[0].popups;
            assert_eq!(menus.len(), 3);
            let last = menus.iter().max_by_key(|m| m.x).unwrap();
            colors.close(&mut app, &mut rig);
            terminal.close(&mut app, &mut rig);
            last.y + last.height
        };
        let pointer = bottom(Parent::Drawn);
        assert_eq!(pointer, HEIGHT, "the last menu slides up to the display edge");
        let shortcuts = [bottom(Parent::Configured), bottom(Parent::Uncommitted)];
        assert_eq!(shortcuts, [pointer; 2], "Colors must end at the same row whether Terminal has its first configure yet or not");
    });
}

#[test]
fn a_menu_of_a_window_under_the_watched_one_covers_it() {
    isolated("input_handler::sight_tests::a_menu_of_a_window_under_the_watched_one_covers_it", || {
        let mut rig = Rig::start();
        // Blue's window beside amber's, under it in the stack: its menus
        // reach over amber's window, and are drawn over every window.
        let mut blue = Program::open(&mut rig, "olo.test.blue", (330, 100));
        let mut amber = Program::open(&mut rig, "olo.test.amber", (100, 100));
        let panel = rig.panels[0].clone();
        let a = amber.watch(&mut rig);
        let over_amber = (-60, 20);

        // A menu over it: hidden, never shown.
        let menu = blue.open_menu(&mut rig, over_amber);
        amber.mark(&mut rig, a);
        amber.draw(&mut rig);
        frame(&mut rig, &panel, at(1));
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Hidden(Hidden::Covered))]);
        // Closed: shown. Its own menu over it is its own content.
        menu.close(&mut blue, &mut rig);
        let own = amber.open_menu(&mut rig, (20, 20));
        frame(&mut rig, &panel, at(2));
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Shown { at: at(2), local: true })]);
        own.close(&mut amber, &mut rig);
        // Opened again while shown: lost.
        let _menu = blue.open_menu(&mut rig, over_amber);
        frame(&mut rig, &panel, at(3));
        assert_eq!(amber.heard(&mut rig), [(a, Heard::Lost(Hidden::Covered))]);
    });
}

#[test]
fn a_program_may_hold_four_watches_and_app_server_thirty_two() {
    isolated("input_handler::sight_tests::a_program_may_hold_four_watches_and_app_server_thirty_two", || {
        let mut rig = Rig::start();
        let mut programs: Vec<Program> = (0..9).map(|n| Program::open(&mut rig, &format!("olo.test.sight-{n}"), (20 * n, 20 * n))).collect();

        // A surface that isn't a window's: ended at once, and not counted.
        let qh = programs[8].queue.handle();
        let bare = programs[8].client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let n = programs[8].watch_surface(&mut rig, &bare);
        assert_eq!(programs[8].heard(&mut rig), [(n, Heard::Ended(End::NotAWindow))]);

        // Four for a program; its fifth is too many.
        for _ in 0..4 {
            programs[0].watch(&mut rig);
        }
        assert_eq!(programs[0].heard(&mut rig), []);
        let fifth = programs[0].watch(&mut rig);
        assert_eq!(programs[0].heard(&mut rig), [(fifth, Heard::Ended(End::TooMany))]);

        // 32 in all: the ninth program's first is too many.
        for p in &mut programs[1..8] {
            for _ in 0..4 {
                p.watch(&mut rig);
            }
            assert_eq!(p.heard(&mut rig), []);
        }
        let refused = programs[8].watch(&mut rig);
        assert_eq!(programs[8].heard(&mut rig), [(refused, Heard::Ended(End::TooMany))]);

        // A program gone takes its watches with it: there's room again,
        // for a watch that works.
        drop(programs.remove(0));
        rig.step();
        let last = programs.last_mut().unwrap();
        let n = last.watch(&mut rig);
        last.mark(&mut rig, n);
        last.draw(&mut rig);
        rig.state.space.map_element(last.window(&rig), (100, 100), true);
        let panel = rig.panels[0].clone();
        frame(&mut rig, &panel, at(1));
        assert_eq!(last.heard(&mut rig), [(n, Heard::Shown { at: at(1), local: true })]);
    });
}
