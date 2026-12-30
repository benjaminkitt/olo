//! The built Olo Rescue, the built dialog (olo-palette) and two apps that
//! capture the keyboard, on a private desktop: an app of someone else's
//! that asks each time it gets the keyboard, as SDL's do, and one of the
//! kit's. The apps are this program run again, and each says in its title
//! what it was told. keyboard_capture.py is the person. In a second case
//! app_server crashes under an app of someone else's that keeps its one
//! request, as a remote desktop's viewer does. Two more have the person use
//! Olo Rescue alone.

use std::{
    io::Write as _,
    os::fd::AsFd as _,
    process::Command,
    time::{Duration, Instant},
};

use olo_kit::{Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, Styled as _, View, WindowOptions, div};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::{
    wp::keyboard_shortcuts_inhibit::zv1::client::{zwp_keyboard_shortcuts_inhibit_manager_v1 as inhibit_manager, zwp_keyboard_shortcuts_inhibitor_v1 as inhibitor},
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

/// Set to `plain` or `kit` where this program runs as an app.
const APP: &str = "OLO_CAPTURE_APP";

#[test]
#[ignore = "live: keyboard capture on a private desktop, with app_server and olo-palette built"]
fn an_app_is_let_have_the_keyboard_and_rescue_takes_it_back() {
    match std::env::var(APP).as_deref() {
        Ok("plain") => Plain::run(false),
        Ok("keeps") => Plain::run(true),
        Ok(_) => olo_kit::run("org.example.Viewer", |_| drop(olo_kit::open_window(WindowOptions::new("Viewer", 420.0, 300.0), Viewer::new))),
        Err(_) => on_a_desktop("asks", &["olo-app-server", "olo-palette"]),
    }
}

/// The window server crashes while an app has the keyboard, and the person
/// refuses when the next one asks. olo-wlproxy keeps the app's window
/// through the crash, and the app went on as if every key were its own.
/// (An app on the kit starts again by itself.)
#[test]
#[ignore = "live: a session on a private desktop whose app_server is killed, with app_server, olo-palette, olo-session and olo-wlproxy built"]
fn a_crash_ends_capture_until_the_person_allows_it_again() {
    on_a_desktop("crash", &["olo-app-server", "olo-palette", "olo-session", "olo-wlproxy"]);
}

/// Rescue left and entered again while the first olo-rescue was still
/// ending showed nothing at all, no terminal and no Leave Rescue, until the
/// keys were pressed once more. And none may start over a locked screen.
#[test]
#[ignore = "live: Olo Rescue on a private desktop, with app_server built"]
fn rescue_entered_again_at_once_has_its_screen() {
    on_a_desktop("again", &["olo-app-server"]);
}

/// In German the Restart button reached into the process list.
#[test]
#[ignore = "live: Olo Rescue on a private desktop, with app_server built"]
fn rescue_keeps_the_desktop_buttons_clear_of_the_processes() {
    on_a_desktop("layout", &["olo-app-server"]);
}

/// The process chosen in Rescue's list quit by itself, and End ended the one
/// that had come to its place in the list: once it was app_server.
#[test]
#[ignore = "live: Olo Rescue on a private desktop, with app_server built"]
fn end_never_moves_on_to_another_process() {
    on_a_desktop("processes", &["olo-app-server"]);
}

/// keyboard_capture.py's `case`, with the programs it needs built.
fn on_a_desktop(case: &str, programs: &[&str]) {
    let target = test_live::desktop_target();
    for name in programs {
        assert!(target.join("debug").join(name).is_file(), "missing {name}, build it first (tools/dev/test-changed does)");
    }
    let scratch = test_dir::new("kc");
    let dir = scratch.path();
    let deadline = Instant::now() + Duration::from_secs(75);
    // (Where the person may end a process, only the desktop's are there.)
    let apart: &[&str] = if matches!(case, "processes" | "layout") { &["/usr/bin/unshare", "--user", "--map-current-user", "--pid", "--fork", "--mount-proc", "--kill-child"] } else { &[] };
    let command = [apart, &["/usr/bin/python3", "-I", "tests/keyboard_capture.py"]].concat();
    let mut child = Command::new(command[0])
        .args(&command[1..])
        .arg(std::env::current_exe().unwrap())
        .arg(case)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.join("home"))
        .env("TMPDIR", dir)
        .env("TSESSION_DIR", dir)
        .env("TSESSION_TREE_ONLY", "1")
        .env("OLO_LANGUAGE", if case == "layout" { "de" } else { "en" })
        .env("TSESSION_PROFILE", "debug")
        .env("CARGO_TARGET_DIR", target)
        // Nothing of the computer's: a test desktop shares its system bus
        // and sound unless told otherwise.
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-system-bus", dir.display()))
        .env("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()))
        .env("OLO_POOL_PORT", "0")
        .env("OLO_POOL_PROXY_PORT", "0")
        .env("OLO_REALTIME", "0")
        .spawn()
        .unwrap();
    let status = test_child::wait(&mut child, deadline);
    if !status.success() {
        // (The folder goes with this test.)
        let log = std::fs::read_to_string(dir.join("desks/s/app_server.log")).unwrap_or_default();
        let last: Vec<&str> = log.lines().rev().take(40).collect();
        eprintln!("The end of the desktop's log:");
        last.iter().rev().for_each(|line| eprintln!("{line}"));
    }
    assert!(status.success(), "keyboard capture on the private desktop: {status}");
}

/// The kit's app: it asks once, as it opens.
struct Viewer {
    focus: FocusHandle,
    captured: bool,
    /// The last key it was told of, with its modifiers.
    key: String,
}

impl Viewer {
    fn new(cx: &mut Cx<Self>) -> Self {
        cx.set_keyboard_capture(true);
        let focus = FocusHandle::new();
        focus.focus(cx);
        Viewer { focus, captured: false, key: String::new() }
    }

    fn say(&self, cx: &mut Cx<Self>) {
        cx.set_window_title(format!("Viewer {} {}", if self.captured { "captured" } else { "free" }, self.key));
    }
}

impl View for Viewer {
    type Message = ();

    fn keyboard_captured(&mut self, on: bool, cx: &mut Cx<Self>) {
        self.captured = on;
        self.say(cx);
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let told = cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
            let m = &e.keystroke.modifiers;
            let held = [(m.control, "ctrl-"), (m.alt, "alt-"), (m.shift, "shift-"), (m.platform, "super-"), (olo_kit::right_control_held(), "command-")];
            v.key = held.into_iter().filter(|(on, _)| *on).map(|(_, name)| name).collect::<String>() + &e.keystroke.key;
            v.say(cx);
        });
        div().size_full().track_focus(&self.focus).on_key_down(told).into_element()
    }
}

/// Someone else's app: it asks for the keyboard each time its window gets
/// it, and drops that as the window loses it.
struct Plain {
    /// It asks the first time only, and goes by what it was told since.
    keeps: bool,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    manager: Option<inhibit_manager::ZwpKeyboardShortcutsInhibitManagerV1>,
    window: Option<(wl_surface::WlSurface, xdg_toplevel::XdgToplevel)>,
    inhibitor: Option<inhibitor::ZwpKeyboardShortcutsInhibitorV1>,
    captured: bool,
    /// The keys pressed, and those let go with a minus before them.
    keys: String,
}

impl Plain {
    fn run(keeps: bool) {
        let connection = Connection::connect_to_env().unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        connection.display().get_registry(&qh, ());
        let mut app = Plain { keeps, compositor: None, shm: None, wm: None, seat: None, manager: None, window: None, inhibitor: None, captured: false, keys: String::new() };
        queue.roundtrip(&mut app).unwrap();
        app.seat.as_ref().unwrap().get_keyboard(&qh, ());
        let surface = app.compositor.as_ref().unwrap().create_surface(&qh, ());
        let toplevel = app.wm.as_ref().unwrap().get_xdg_surface(&surface, &qh, ()).get_toplevel(&qh, ());
        toplevel.set_app_id("org.example.Machines".into());
        toplevel.set_title("Fedora".into());
        surface.commit();
        app.window = Some((surface, toplevel));
        while queue.blocking_dispatch(&mut app).is_ok() {}
    }

    fn say(&self) {
        let (_, toplevel) = self.window.as_ref().unwrap();
        toplevel.set_title(format!("Fedora {}{}", if self.captured { "captured" } else { "free" }, self.keys));
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Plain {
    fn event(app: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_registry::Event::Global { name, interface, .. } = event else { return };
        match interface.as_str() {
            "wl_compositor" => app.compositor = Some(registry.bind(name, 4, qh, ())),
            "wl_shm" => app.shm = Some(registry.bind(name, 1, qh, ())),
            "wl_seat" => app.seat = Some(registry.bind(name, 4, qh, ())),
            "xdg_wm_base" => app.wm = Some(registry.bind(name, 1, qh, ())),
            "zwp_keyboard_shortcuts_inhibit_manager_v1" => app.manager = Some(registry.bind(name, 1, qh, ())),
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Plain {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Plain {
    fn event(app: &mut Self, xdg: &xdg_surface::XdgSurface, event: xdg_surface::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let xdg_surface::Event::Configure { serial } = event else { return };
        xdg.ack_configure(serial);
        const W: i32 = 640;
        const H: i32 = 440;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&vec![0x40; (W * H * 4) as usize]).unwrap();
        let pool = app.shm.as_ref().unwrap().create_pool(file.as_fd(), W * H * 4, qh, ());
        let (surface, _) = app.window.as_ref().unwrap();
        surface.attach(Some(&pool.create_buffer(0, W, H, W * 4, wl_shm::Format::Xrgb8888, qh, ())), 0, 0);
        surface.damage_buffer(0, 0, W, H);
        surface.commit();
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Plain {
    fn event(app: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Enter { .. } if app.inhibitor.is_some() => {}
            wl_keyboard::Event::Leave { .. } if app.keeps => {}
            wl_keyboard::Event::Enter { surface, .. } => {
                let (manager, seat) = (app.manager.as_ref().unwrap(), app.seat.as_ref().unwrap());
                app.inhibitor = Some(manager.inhibit_shortcuts(&surface, seat, qh, ()));
            }
            wl_keyboard::Event::Leave { .. } => {
                app.captured = false;
                app.inhibitor.take().unwrap().destroy();
            }
            wl_keyboard::Event::Key { key, state, .. } => {
                let up = if state == wayland_client::WEnum::Value(wl_keyboard::KeyState::Released) { "-" } else { "" };
                app.keys += &format!(" {up}{key}");
                app.say();
            }
            _ => {}
        }
    }
}

impl Dispatch<inhibitor::ZwpKeyboardShortcutsInhibitorV1, ()> for Plain {
    fn event(app: &mut Self, _: &inhibitor::ZwpKeyboardShortcutsInhibitorV1, event: inhibitor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        app.captured = matches!(event, inhibitor::Event::Active);
        app.say();
    }
}

delegate_noop!(Plain: ignore wl_compositor::WlCompositor);
delegate_noop!(Plain: ignore wl_shm::WlShm);
delegate_noop!(Plain: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Plain: ignore wl_buffer::WlBuffer);
delegate_noop!(Plain: ignore wl_surface::WlSurface);
delegate_noop!(Plain: ignore wl_seat::WlSeat);
delegate_noop!(Plain: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Plain: ignore inhibit_manager::ZwpKeyboardShortcutsInhibitManagerV1);
