//! Which popups app_server puts its shadow under, seen in its screenshots:
//! one that shows all of its surface, not one that keeps a margin for a
//! shadow of its own (Firefox's had two, the second with steps in it).

#[path = "../../../tools/dev/test_dir.rs"]
#[allow(dead_code)] // (Shared: each test uses some of it.)
mod test_dir;

#[allow(dead_code)]
mod headless;

use std::{
    io::Write as _,
    os::{fd::AsFd as _, unix::net::UnixStream},
};

use headless::{Server, pump_until};
use olo_protocol::{ImageFormat, Reply, Request};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::xdg::shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base};

const WINDOW: (i32, i32) = (400, 300);
const POPUP: (i32, i32) = (120, 80);
const WHITE: u32 = 0xffff_ffff;
const RED: u32 = 0xffff_0000;

#[derive(Default)]
pub struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    configured: usize,
    synced: usize,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, .. } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, 4, qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => c.shell = Some(registry.bind(name, 1, qh, ())),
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
            xdg.ack_configure(serial);
            c.configured += 1;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        c.synced += 1;
    }
}

delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore xdg_popup::XdgPopup);
delegate_noop!(Client: xdg_positioner::XdgPositioner);
delegate_noop!(Client: wl_compositor::WlCompositor);
delegate_noop!(Client: wl_region::WlRegion);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);

struct App {
    server: Server,
    connection: Connection,
    queue: EventQueue<Client>,
    client: Client,
}

impl App {
    fn sync(&mut self) {
        let n = self.client.synced;
        self.connection.display().sync(&self.queue.handle(), ());
        pump_until(self.server.deadline, &mut self.queue, &mut self.client, "a round trip", |c| c.synced > n);
    }

    fn surface(&self) -> (wl_surface::WlSurface, xdg_surface::XdgSurface) {
        let qh = self.queue.handle();
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = self.client.shell.as_ref().unwrap().get_xdg_surface(&surface, &qh, ());
        (surface, xdg)
    }

    /// Commits `surface` bare, then, once it's configured, drawn.
    fn show(&mut self, surface: &wl_surface::WlSurface, (w, h): (i32, i32), color: u32, format: wl_shm::Format) {
        let n = self.client.configured;
        surface.commit();
        pump_until(self.server.deadline, &mut self.queue, &mut self.client, "a configure", |c| c.configured > n);
        let mut file = tempfile::tempfile_in(self.server.dir.path()).unwrap();
        file.write_all(&color.to_le_bytes().repeat((w * h) as usize)).unwrap();
        let qh = self.queue.handle();
        let pool = self.client.shm.as_ref().unwrap().create_pool(file.as_fd(), w * h * 4, &qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, format, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, w, h);
        surface.commit();
        self.sync();
    }

    /// Whether the white window is darker by the foot of a red popup on it,
    /// which takes input in `input` (everywhere, if it doesn't say).
    fn shadowed(&mut self, on: &xdg_surface::XdgSurface, format: wl_shm::Format, input: Option<&[[i32; 4]]>) -> bool {
        let qh = self.queue.handle();
        let place = self.client.shell.as_ref().unwrap().create_positioner(&qh, ());
        place.set_size(POPUP.0, POPUP.1);
        place.set_anchor_rect(0, 0, WINDOW.0, WINDOW.1);
        let (surface, xdg) = self.surface();
        let popup = xdg.get_popup(Some(on), &place, &qh, ());
        if let Some(input) = input {
            let region = self.client.compositor.as_ref().unwrap().create_region(&qh, ());
            input.iter().for_each(|[x, y, w, h]| region.add(*x, *y, *w, *h));
            surface.set_input_region(Some(&region));
        }
        xdg.set_window_geometry(0, 0, POPUP.0, POPUP.1);
        self.show(&surface, POPUP, RED, format);

        let path = self.server.dir.path().join("shot.png");
        let shot = Request::Screenshot { path: path.to_string_lossy().into_owned(), output: None, window: None, border: true, pointer: false, format: ImageFormat::Png, as_shown: false };
        let reply = self.server.request(&shot);
        assert!(matches!(reply, Reply::Ok), "no screenshot: {reply:?}");
        let shot = image::open(&path).unwrap().to_rgb8();
        let red: Vec<(u32, u32)> = shot.enumerate_pixels().filter(|(_, _, p)| p.0 == [255, 0, 0]).map(|(x, y, _)| (x, y)).collect();
        let (first, last) = (red.first().expect("the popup shows"), red.last().unwrap());
        let below = shot.get_pixel((first.0 + last.0) / 2, last.1 + 2).0;

        popup.destroy();
        xdg.destroy();
        surface.destroy();
        self.sync();
        below != [255, 255, 255]
    }
}

#[test]
#[ignore = "live: Wayland popup shadows on a private software display"]
fn a_popup_with_a_margin_of_its_own_has_one_shadow() {
    let server = Server::start();
    let connection = Connection::from_socket(UnixStream::connect(&server.wayland).unwrap()).unwrap();
    let queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());
    let mut app = App { server, connection, queue, client: Client::default() };
    app.sync();
    let (surface, window) = app.surface();
    window.get_toplevel(&app.queue.handle(), ()).set_app_id("olo.test.shadow".into());
    app.show(&surface, WINDOW, WHITE, wl_shm::Format::Xrgb8888);

    use wl_shm::Format::{Argb8888, Xrgb8888};
    assert!(app.shadowed(&window, Argb8888, None), "a menu with round corners (Qt's) has app_server's shadow");
    assert!(app.shadowed(&window, Xrgb8888, Some(&[])), "an opaque tip that takes no input (the kit's) has it");
    // A region made of several strips can leave a hole in the
    // center or cut off the corners and still reach the outside.
    let rim = [[0, 0, 120, 8], [0, 72, 120, 8], [0, 8, 8, 64], [112, 8, 8, 64]];
    assert!(app.shadowed(&window, Argb8888, Some(&rim)), "a hole in the center is not a margin");
    let sides = [[0, 4, 120, 72], [4, 1, 112, 78]];
    assert!(app.shadowed(&window, Argb8888, Some(&sides)), "the sides of the popup take input");
    let inside = [4, 4, POPUP.0 - 8, POPUP.1 - 8];
    assert!(!app.shadowed(&window, Argb8888, Some(&[inside])), "a menu with a margin (Firefox's) has only its own");
    assert!(!app.shadowed(&window, Argb8888, Some(&[])), "nor has a tip that isn't opaque and takes no input (Firefox's)");
}
