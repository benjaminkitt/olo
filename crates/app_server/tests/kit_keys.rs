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

// (Its Wayland pump is for a test's own client in process.)
#[allow(dead_code)]
mod headless;
use headless::Server;

/// The Wayland client type headless's pump is written for: this test has
/// none in process.
pub struct Client;

use std::{
    io::{BufRead as _, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Instant,
};

use olo_interface::{Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, Styled as _, View, WindowSpec, div};
use olo_protocol::{EventKind, Reply, Request, SyntheticEvent};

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
        let dir = server.dir.path();
        let compose = dir.join("Compose");
        std::fs::write(&compose, "<dead_circumflex> <e> : \"ê\" ecircumflex\n").unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", test, "--nocapture", "--test-threads=1"])
            .env_clear()
            .env(PROGRAM, "1")
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TMPDIR", dir)
            .env("HOME", dir.join("h"))
            .env("XDG_RUNTIME_DIR", dir.join("r"))
            .env("WAYLAND_DISPLAY", server.wayland.file_name().unwrap())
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

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn a_kit_program_hears_a_keys_place_and_what_it_began() {
    if std::env::var_os(PROGRAM).is_some() {
        return olo_interface::run("olo.test.kit-keys", |app| {
            app.open_window(WindowSpec { no_parent: true, ..WindowSpec::new("Keys", 300.0, 200.0) }, |cx| {
                let focus = FocusHandle::new();
                focus.focus(cx);
                Keys(focus)
            });
        });
    }
    let server = Server::start();
    let program = Program::start(&server, "a_kit_program_hears_a_keys_place_and_what_it_began");
    let names = |layout: &str, keys: &[u32]| program.told(&server, layout, keys).split(' ').next().unwrap().to_owned();
    assert_eq!(names("ru", &[COMMAND, LEFT_BRACKET]), "BracketLeft/Key4122");
    assert_eq!(names("us", &[COMMAND, BESIDE_Z]), "Key86");
    assert_eq!(program.told(&server, "de", &[GRAVE]), "Grave/Key4137 nothing true");
    assert_eq!(program.told(&server, "de", &[E]), "E/Key4114 ê false");
}
