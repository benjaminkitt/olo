//! What a kit program is told of the keys pressed on a keyboard with
//! another layout, on a headless app_server with a real program (this
//! test's binary run again).
//!
//! - A key that a shortcut has by its place has that name in the program
//!   too: Х on a Russian keyboard (`Key4122`), and the key left of Z on a US
//!   one. app_server recorded the shortcut by it, and the program never
//!   heard the name.
//! - The first key of ê on a German keyboard is said to have typed nothing
//!   yet. An agent's screen shown in a window was sent ` for it.

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

// (Its Wayland pump is for a test's own client in process.)
#[allow(dead_code)]
mod headless;
use headless::Server;

/// The test can give the program a Wayland socket without Olo's private
/// extensions, as on a compositor predating the pointer entry signal.
pub struct Client;

use std::{
    io::{BufRead as _, BufReader},
    os::{
        fd::AsFd,
        unix::net::{UnixListener, UnixStream},
    },
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Instant,
};

use olo_interface::{Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, Styled as _, View, WindowSpec, div};
use olo_protocol::{EventKind, Reply, Request, SyntheticEvent};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry,
};
use wayland_protocols::wp::security_context::v1::client::{wp_security_context_manager_v1::WpSecurityContextManagerV1, wp_security_context_v1::WpSecurityContextV1};

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Client {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
wayland_client::delegate_noop!(Client: ignore WpSecurityContextManagerV1);
wayland_client::delegate_noop!(Client: ignore WpSecurityContextV1);

fn without_extensions(server: &Server, socket: &std::path::Path) -> UnixStream {
    let connection = Connection::from_socket(UnixStream::connect(&server.wayland).unwrap()).unwrap();
    let (globals, queue) = registry_queue_init::<Client>(&connection).unwrap();
    let qh = queue.handle();
    let manager: WpSecurityContextManagerV1 = globals.bind(&qh, 1..=1, ()).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let (end, keep) = UnixStream::pair().unwrap();
    let context = manager.create_listener(listener.as_fd(), end.as_fd(), &qh, ());
    context.set_sandbox_engine("olo-test".into());
    context.commit();
    connection.roundtrip().unwrap();
    keep
}

/// Set where this binary runs as the program.
const PROGRAM: &str = "OLO_KIT_KEYS_PROGRAM";
/// What the program writes before each key it is told of.
const TOLD: &str = "told of a key: ";
const COMMAND: u32 = 125;
const E: u32 = 18;
const LEFT_BRACKET: u32 = 26;
const GRAVE: u32 = 41;
const BESIDE_Z: u32 = 86;

/// A window that says each key it is told of.
struct Keys(FocusHandle);

impl View for Keys {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let told = cx.listener(|_: &mut Keys, e: &KeyDownEvent, _| {
            let k = &e.keystroke;
            let names: Vec<String> = k.names.into_iter().flat_map(|names| names.all()).map(|name| name.to_string()).collect();
            println!("\n{TOLD}{} {} {}", names.join("/"), k.key_char.as_deref().unwrap_or("nothing"), k.composing);
        });
        div().size_full().track_focus(&self.0).on_key_down(told).into_element()
    }
}

/// The program, its window opened with the keyboard its own.
struct Program {
    child: Child,
    told: mpsc::Receiver<String>,
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Program {
    fn start(server: &Server, test: &str) -> Self {
        Self::start_on(server, test, &server.wayland)
    }

    fn start_on(server: &Server, test: &str, socket: &std::path::Path) -> Self {
        let dir = server.dir.path();
        let compose = dir.join("Compose");
        std::fs::write(&compose, "<dead_circumflex> <e> : \"ê\" ecircumflex\n").unwrap();
        let invocation = test_invocation::Invocation { marker: PROGRAM, test, args: &["--ignored", "--exact", test, "--nocapture", "--test-threads=1"] };
        let child = invocation
            .prepare(Command::new(std::env::current_exe().unwrap()).env_clear())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TMPDIR", dir)
            .env("HOME", dir.join("h"))
            .env("XDG_RUNTIME_DIR", dir.join("r"))
            .env("WAYLAND_DISPLAY", socket.file_name().unwrap())
            .env(olo_protocol::SOCKET_ENV, server.ipc_path())
            .env("XCOMPOSEFILE", compose)
            .env("OLO_REALTIME", "0")
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            // Drawn in software, never on the person's GPU.
            .env("LIBGL_ALWAYS_SOFTWARE", "1")
            .env("MESA_SHADER_CACHE_DISABLE", "true")
            .env("VK_LOADER_DRIVERS_SELECT", "lvp*")
            .env("LP_NUM_THREADS", "2")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(dir.join("program.stderr")).unwrap())
            .spawn()
            .expect("start a kit program");
        let (tell, told) = mpsc::channel();
        let mut program = Program { child, told };
        let lines = BufReader::new(program.child.stdout.take().unwrap()).lines();
        std::thread::spawn(move || lines.map_while(Result::ok).filter_map(|line| line.strip_prefix(TOLD).map(str::to_owned)).try_for_each(|key| tell.send(key)));
        let mut events = server.ipc().into_events_of(&[EventKind::Windows, EventKind::Painted]).unwrap();
        loop {
            let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no window list") };
            // (It has the keyboard before it has drawn. A key means nothing
            // to it until then.)
            if windows.iter().any(|w| w.title == "Keys" && w.focused && !w.settling) {
                return program;
            }
            assert!(matches!(events.next(), Some(Ok(_))), "hit the hang guard waiting for the program's window");
        }
    }

    /// What it is told as `keys` are pressed together, on a keyboard with
    /// `layout`.
    fn told(&self, server: &Server, layout: &str, keys: &[u32]) -> String {
        let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
        settings.keyboard.layout = layout.into();
        settings.keyboard.layout_from_computer = Some(false);
        server.ask(Request::SetSettings { settings });
        let down = keys.iter().map(|&key| SyntheticEvent::Key { key, pressed: true });
        let up = keys.iter().rev().map(|&key| SyntheticEvent::Key { key, pressed: false });
        server.ask(Request::Synthetic { events: down.chain(up).collect() });
        let left = server.deadline.saturating_duration_since(Instant::now());
        self.told.recv_timeout(left).unwrap_or_else(|e| panic!("the program was told of no key {keys:?} on {layout}: {e}"))
    }
}

struct Guarded;

impl View for Guarded {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div()
            .size_full()
            .guards_clicks()
            .on_window_mouse_down(|_, _| println!("\n{TOLD}down"))
            .on_window_mouse_up(|_, _| println!("\n{TOLD}up"))
            .on_click(|_, _| println!("\n{TOLD}click"))
            .on_window_key_down(|_, _| println!("\n{TOLD}done"))
            .into_element()
    }
}

fn click_after_opening(test: &str, legacy: bool) {
    let invocation = test_invocation::Invocation { marker: PROGRAM, test, args: &["--ignored", "--exact", test, "--nocapture", "--test-threads=1"] };
    if invocation.is_child() {
        return olo_interface::run("olo.test.kit-keys", |app| {
            app.open_window(WindowSpec { no_parent: true, ..WindowSpec::new("Keys", 360.0, 240.0) }, |_| Guarded);
        });
    }
    let server = Server::start();
    let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
    settings.tiling.new_window_place = Some(olo_protocol::NewWindowPlace::Center);
    server.ask(Request::SetSettings { settings });
    let Reply::UsableAreas { areas } = server.request(&Request::UsableAreas) else { panic!("no usable areas") };
    let area = &areas[0].area;
    server.ask(Request::Synthetic { events: vec![SyntheticEvent::Move { x: f64::from(area.width / 2), y: f64::from(area.height / 2) }] });
    let older = server.wayland.with_file_name("older");
    let _socket = legacy.then(|| without_extensions(&server, &older));
    let program = Program::start_on(&server, test, if legacy { &older } else { &server.wayland });
    let button = |pressed| SyntheticEvent::Button { button: 0x110, pressed };
    // Release the first press after a move. Its release still belongs
    // to it. A fresh press at the new position goes through as usual.
    server.ask(Request::Synthetic {
        events: vec![
            button(true),
            SyntheticEvent::MoveBy { dx: 48., dy: 0. },
            button(false),
            button(true),
            button(false),
            SyntheticEvent::Key { key: E, pressed: true },
            SyntheticEvent::Key { key: E, pressed: false },
        ],
    });
    let heard: Vec<_> = std::iter::from_fn(|| {
        let message = program.told.recv_timeout(server.deadline.saturating_duration_since(Instant::now())).expect("the key after the clicks");
        (message != "done").then_some(message)
    })
    .collect();
    let click = ["down", "up", "click"];
    assert_eq!(heard, click.repeat(if legacy { 2 } else { 1 }));
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn a_guarded_press_and_release_skip_the_windows_listeners() {
    click_after_opening("a_guarded_press_and_release_skip_the_windows_listeners", false);
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn a_click_without_an_entry_signal_reaches_the_window() {
    click_after_opening("a_click_without_an_entry_signal_reaches_the_window", true);
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn a_kit_program_hears_a_keys_place_and_what_it_began() {
    let test = "a_kit_program_hears_a_keys_place_and_what_it_began";
    let invocation = test_invocation::Invocation { marker: PROGRAM, test, args: &["--ignored", "--exact", test, "--nocapture", "--test-threads=1"] };
    if invocation.is_child() {
        return olo_interface::run("olo.test.kit-keys", |app| {
            app.open_window(WindowSpec { no_parent: true, ..WindowSpec::new("Keys", 300.0, 200.0) }, |cx| {
                let focus = FocusHandle::new();
                focus.focus(cx);
                Keys(focus)
            });
        });
    }
    let server = Server::start();
    let program = Program::start(&server, test);
    let names = |layout: &str, keys: &[u32]| program.told(&server, layout, keys).split(' ').next().unwrap().to_owned();
    assert_eq!(names("ru", &[COMMAND, LEFT_BRACKET]), "BracketLeft/Key4122");
    assert_eq!(names("us", &[COMMAND, BESIDE_Z]), "Key86");
    assert_eq!(program.told(&server, "de", &[GRAVE]), "Grave/Key4137 nothing true");
    assert_eq!(program.told(&server, "de", &[E]), "E/Key4114 ê false");
}

/// The window can remove its preedit while the display still holds
/// a dead key. The next letter must arrive without that accent.
#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn undo_in_a_field_releases_the_pending_dead_key() {
    use olo_kit::widgets::{TextField, text_field};
    struct Form(olo_interface::Child<TextField>);
    impl View for Form {
        type Message = ();
        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            div().size_full().child(self.0.element()).on_key_up(cx.listener(|form: &mut Self, _, cx| {
                let field = form.0.read(cx);
                println!("\n{TOLD}{}|{}", field.is_composing(), field.text());
            }))
        }
    }

    let test = "undo_in_a_field_releases_the_pending_dead_key";
    let invocation = test_invocation::Invocation { marker: PROGRAM, test, args: &["--ignored", "--exact", test, "--nocapture", "--test-threads=1"] };
    if invocation.is_child() {
        return olo_kit::run("olo.test.kit-field", |_| {
            olo_kit::open_window(olo_kit::WindowOptions::new("Keys", 300., 120.), |cx| {
                let field = text_field(cx, |f| f.name("Name"));
                field.focus(cx);
                Form(field)
            });
        });
    }
    let server = Server::start();
    let program = Program::start(&server, test);
    let key = |keys: &[u32]| program.told(&server, "de", keys);
    assert_eq!(key(&[GRAVE]), "true|^");
    assert_eq!(key(&[E]), "false|ê");
    assert_eq!(key(&[GRAVE]), "true|ê^");
    // Ctrl+Z on the German layout.
    assert_eq!(key(&[29, 21]), "false|ê");
    assert_eq!(key(&[E]), "false|êe");
}

/// The same menu group Armada uses, with a focused view behind it.
struct Commands(FocusHandle);

impl olo_kit::View for Commands {
    type Message = ();

    fn body(&mut self, cx: &mut olo_kit::Cx<Self>) -> Element {
        // Armada receives Command with the extra Shift reserved for terminals.
        let bar = olo_kit::MenuBar::raw(cx, vec![olo_kit::Menu::new("Project").item("Choose Host", "host.choose")]);
        let input = div().size_full().track_focus(&self.0).agent("Button", "Sample").agent_clickable(true).on_key_down(cx.listener(|_, e: &KeyDownEvent, _| {
            if e.keystroke.key == "h" {
                println!("\n{TOLD}letter");
            }
        }));
        div().size_full().flex().flex_col().child(bar).child(input).into_element()
    }

    fn command(&mut self, command: &str, _: &mut olo_kit::Cx<Self>) -> bool {
        println!("\n{TOLD}{command}");
        true
    }
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn a_desktop_command_ends_a_shortcut_waiting_in_the_window() {
    let test = "a_desktop_command_ends_a_shortcut_waiting_in_the_window";
    let invocation = test_invocation::Invocation { marker: PROGRAM, test, args: &["--ignored", "--exact", test, "--nocapture", "--test-threads=1"] };
    if invocation.is_child() {
        return olo_kit::run("olo.armada", |_| {
            olo_kit::open_window(olo_kit::WindowOptions::new("Keys", 420., 280.), |cx| {
                let focus = FocusHandle::new();
                focus.focus(cx);
                Commands(focus)
            });
        });
    }
    let server = Server::start();
    let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
    settings.keyboard.hints = true;
    settings.keyboard.layout = "us".into();
    settings.keyboard.layout_from_computer = Some(false);
    server.ask(Request::SetSettings { settings });
    let program = Program::start(&server, test);
    let press = |keys: &[u32]| {
        let down = keys.iter().map(|&key| SyntheticEvent::Key { key, pressed: true });
        let up = keys.iter().rev().map(|&key| SyntheticEvent::Key { key, pressed: false });
        server.ask(Request::Synthetic { events: down.chain(up).collect() });
    };
    let begin = || press(&[COMMAND, 32]); // Command+D
    let finish = || {
        press(&[35]); // H
        program.told.recv_timeout(server.deadline.saturating_duration_since(Instant::now())).expect("the program should report H or Choose Host")
    };
    begin();
    assert_eq!(finish(), "host.choose");

    begin();
    press(&[29, 56, 105]); // Tile left
    let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no windows") };
    assert!(windows.iter().any(|w| w.focused && w.tiled));
    let tiled = finish();

    begin();
    press(&[29]);
    press(&[29]);
    while !matches!(server.request(&Request::Hints), Reply::Hints { hints } if !hints.is_empty()) {
        assert!(Instant::now() < server.deadline, "waiting for the keyboard hints");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    press(&[1]);
    let hints = finish();

    begin();
    press(&[29, 56, COMMAND, 34]); // Show Places
    assert!(matches!(server.request(&Request::Snap), Reply::Snap { snap } if snap.keyboard));
    press(&[1]);
    let guide = finish();

    begin();
    press(&[120]); // The dedicated Overview key
    assert!(matches!(server.request(&Request::Overview { show: None, app: None }), Reply::Overview { overview } if overview.shown));
    press(&[1]);
    let overview = finish();
    assert_eq!([tiled, hints, guide, overview], ["letter"; 4]);
}
