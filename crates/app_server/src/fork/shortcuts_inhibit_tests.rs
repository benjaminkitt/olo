//! A real Wayland client, on a compositor with no display, holding the
//! keyboard and asking (or not) for every key; ⌘Space pressed as a
//! keyboard would press it.

use std::{
    os::{fd::AsFd, fd::AsRawFd, unix::net::UnixStream},
    sync::Arc,
    time::Instant,
};

use smithay::utils::SERIAL_COUNTER;
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::{
    wp::keyboard_shortcuts_inhibit::zv1::client::{zwp_keyboard_shortcuts_inhibit_manager_v1 as manager, zwp_keyboard_shortcuts_inhibitor_v1 as inhibitor},
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

use crate::{
    state::ClientState,
    test_panels::{HANG_GUARD, HEIGHT, Rig, WIDTH, isolated, ready},
};

const KEY_LEFTMETA: u32 = 125;
const KEY_SPACE: u32 = 57;

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    inhibits: Option<manager::ZwpKeyboardShortcutsInhibitManagerV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    active: bool,
    /// (evdev code, pressed) as the window received them.
    keys: Vec<(u32, bool)>,
    synced: usize,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => c.shell = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" => c.seat = Some(registry.bind(name, version.min(5), qh, ())),
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => c.inhibits = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Client {
    fn event(c: &mut Self, seat: &wl_seat::WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event
            && c.keyboard.is_none()
            && caps.contains(wl_seat::Capability::Keyboard)
        {
            c.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Client {
    fn event(c: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_keyboard::Event::Key { key, state: WEnum::Value(state), .. } = event {
            c.keys.push((key, state == wl_keyboard::KeyState::Pressed));
        }
    }
}

impl Dispatch<inhibitor::ZwpKeyboardShortcutsInhibitorV1, ()> for Client {
    fn event(c: &mut Self, _: &inhibitor::ZwpKeyboardShortcutsInhibitorV1, event: inhibitor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            inhibitor::Event::Active => c.active = true,
            inhibitor::Event::Inactive => c.active = false,
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        c.synced += 1;
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(_: &mut Self, shell: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, wl_surface::WlSurface> for Client {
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

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore manager::ZwpKeyboardShortcutsInhibitManagerV1);

struct Window {
    connection: Connection,
    queue: EventQueue<Client>,
    client: Client,
    surface: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    _toplevel: xdg_toplevel::XdgToplevel,
}

impl Window {
    /// A window mapped on the first panel, with the keyboard.
    fn focused(rig: &mut Rig) -> Self {
        let (server, peer) = UnixStream::pair().unwrap();
        rig.state.display_handle.insert_client(server, Arc::new(ClientState::default())).unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let _registry = connection.display().get_registry(&qh, ());
        roundtrip(rig, &connection, &mut queue, &mut client);
        roundtrip(rig, &connection, &mut queue, &mut client);
        assert!(client.keyboard.is_some() && client.inhibits.is_some(), "the client bound a keyboard and the inhibitor manager");
        let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = client.shell.as_ref().unwrap().get_xdg_surface(&surface, &qh, surface.clone());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_app_id("olo.test.remote-desktop".into());
        surface.commit();
        let mut window = Self { connection, queue, client, surface, _xdg: xdg, _toplevel: toplevel };
        let deadline = Instant::now() + HANG_GUARD;
        let mapped = loop {
            window.sync(rig);
            if let Some(w) = rig.state.space.elements().find(|w| w.app_id() == "olo.test.remote-desktop" && w.content_size().w > 0).cloned() {
                break w;
            }
            assert!(Instant::now() < deadline, "hit the hang guard waiting for the window to map");
        };
        rig.state.space.map_element(mapped.clone(), (0, 0), false);
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        keyboard.set_focus(&mut rig.state, Some(mapped.into()), SERIAL_COUNTER.next_serial());
        window.sync(rig);
        assert!(rig.state.focused_window().is_some(), "the window has the keyboard");
        window
    }

    fn sync(&mut self, rig: &mut Rig) {
        roundtrip(rig, &self.connection, &mut self.queue, &mut self.client);
    }

    /// Ask for every key.
    fn inhibit(&mut self, rig: &mut Rig) -> inhibitor::ZwpKeyboardShortcutsInhibitorV1 {
        let seat = self.client.seat.clone().unwrap();
        let held = self.client.inhibits.as_ref().unwrap().inhibit_shortcuts(&self.surface, &seat, &self.queue.handle(), ());
        self.sync(rig);
        assert!(self.client.active, "the compositor granted the wish");
        held
    }

    fn command_space(&mut self, rig: &mut Rig) -> Vec<(u32, bool)> {
        rig.state.press_physical(&[KEY_LEFTMETA, KEY_SPACE]);
        self.sync(rig);
        std::mem::take(&mut self.client.keys)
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

const EVERY_KEY: [(u32, bool); 4] = [(KEY_LEFTMETA, true), (KEY_SPACE, true), (KEY_SPACE, false), (KEY_LEFTMETA, false)];

#[test]
fn command_space_is_olos_until_the_window_asks_for_every_key() {
    isolated("fork::shortcuts_inhibit::tests::command_space_is_olos_until_the_window_asks_for_every_key", || {
        super::reset();
        let mut rig = Rig::start();
        let mut window = Window::focused(&mut rig);

        // Olo's: Space, under ⌘, never reaches the window.
        let olos = window.command_space(&mut rig);
        assert!(!olos.contains(&(KEY_SPACE, true)), "⌘Space was Olo's before the window asked: {olos:?}");

        // Asked for: every key, as pressed, presses and releases.
        let held = window.inhibit(&mut rig);
        assert_eq!(window.command_space(&mut rig), EVERY_KEY);

        // The wish withdrawn: Olo's again.
        held.destroy();
        window.sync(&mut rig);
        let olos = window.command_space(&mut rig);
        assert!(!olos.contains(&(KEY_SPACE, true)), "⌘Space was Olo's once the wish was withdrawn: {olos:?}");
    });
}
