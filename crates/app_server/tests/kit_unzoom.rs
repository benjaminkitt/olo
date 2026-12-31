//! A kit window that app_server leaves to size itself comes back at its
//! own size: out of a zoom with no size given, and out of full screen
//! when it opened full screen. Each case runs on a headless app_server
//! at 1×, 1.5× and 2×, with a real kit program (this test's binary run
//! again).
//!
//! A zoom glides there, and each step's size used to reach the kit as a
//! size of its own, the last one at the zoom's size before it was told
//! it was zoomed. A child window, which a drag takes out of a zoom with
//! no size given, came back at the zoom's size, and at 1× hung off its
//! display. A window opened full screen has no frame of its own for
//! app_server to give back, and stayed screen-sized.

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

// (Its Wayland pump is for a test's own client in process; the program
// here is the kit's, in a process of its own.)
#[allow(dead_code)]
mod headless;
use headless::Server;

/// The Wayland client type headless's pump is written for: this test has
/// none in process.
pub struct Client;

use std::{
    io::{BufRead, Write as _},
    process::{Child, ChildStdin, Command, Stdio},
};

use olo_interface::{Cx, Element, IntoElement as _, Styled as _, View, WindowKind, WindowSpec, div};
use olo_protocol::{DragKey, EventKind, Frame, Reply, Request, SyntheticEvent, WindowInfo};

/// Which program this binary runs as, when it runs as one.
const PROGRAM: &str = "OLO_KIT_UNZOOM_PROGRAM";
/// The scales each case runs at.
const SCALES: [f64; 3] = [1.0, 1.5, 2.0];
const ALT: u32 = 56;
const BTN_LEFT: u32 = 0x110;

/// A window with nothing in it.
struct Plain;

impl View for Plain {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }
}

/// The program, its window opened and then driven by lines on its
/// standard input. `unzoom`: a window "Own", and on "child" a child
/// window over it ("Child", whose parent it is, as a kit app's
/// `WindowOptions::child` opens it). `full`: a window "Full" opened full
/// screen, and on "leave" out of it.
fn program(kind: &str) {
    let app_id = format!("olo.test.kit-unzoom-{kind}");
    let kind = kind.to_owned();
    olo_interface::run(&app_id, move |app| {
        let spec = if kind == "full" {
            WindowSpec { fullscreen: true, no_parent: true, ..WindowSpec::new("Full", 300.0, 200.0) }
        } else {
            WindowSpec { no_parent: true, ..WindowSpec::new("Own", 300.0, 200.0) }
        };
        if kind == "text" {
            app.open_window(spec, |_| TextMode);
            return;
        }
        let window = app.open_window(spec, |_| Plain);
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                match line.as_str() {
                    "child" => window.update(|_, cx| {
                        let _ = cx.open_window_here(WindowSpec { kind: WindowKind::Floating, ..WindowSpec::new("Child", 260.0, 180.0) }, |_| Plain);
                    }),
                    "leave" => window.update(|_, cx| cx.toggle_fullscreen()),
                    _ => {}
                }
            }
        });
    });
}

/// Report what a kit view actually draws with, including changes
/// while the same window stays on screen.
struct TextMode;

impl View for TextMode {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let title = format!("{} {:?}", cx.scale_factor(), cx.text_rendering());
        cx.set_window_title(title);
        div().size_full().into_element()
    }
}

/// The program, as the test drives it.
struct Program {
    child: Child,
    input: ChildStdin,
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Program {
    fn start(server: &Server, test: &str, kind: &str) -> Self {
        let dir = server.dir.path();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", test, "--nocapture", "--test-threads=1"])
            .env_clear()
            .env(PROGRAM, kind)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TMPDIR", dir)
            .env("HOME", dir.join("h"))
            .env("XDG_RUNTIME_DIR", dir.join("r"))
            .env("WAYLAND_DISPLAY", server.wayland.file_name().unwrap())
            .env("OLO_REALTIME", "0")
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            // Drawn in software, never on the person's GPU.
            .env("LIBGL_ALWAYS_SOFTWARE", "1")
            .env("MESA_SHADER_CACHE_DISABLE", "true")
            .env("VK_LOADER_DRIVERS_SELECT", "lvp*")
            .env("LP_NUM_THREADS", "2")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join(format!("{kind}.stderr"))).unwrap())
            .spawn()
            .expect("start a kit program");
        let input = child.stdin.take().unwrap();
        Program { child, input }
    }

    fn tell(&mut self, line: &str) {
        writeln!(self.input, "{line}").expect("the kit program reads its input");
    }
}

/// The windows listed once `done` holds for them. A window's frame and
/// whether it is settling come only with `ListWindows`, and a frame's
/// change alone sends no `WindowsChanged`, so the list is asked again as
/// each change or painted frame is told: nothing is looked for on a
/// timer.
fn windows_once(server: &Server, what: &str, done: impl Fn(&[WindowInfo]) -> bool) -> Vec<WindowInfo> {
    let mut events = server.ipc().into_events_of(&[EventKind::Windows, EventKind::Painted]).unwrap();
    loop {
        let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no window list") };
        if done(&windows) {
            return windows;
        }
        if !matches!(events.next(), Some(Ok(_))) {
            panic!("hit the hang guard waiting for {what}\nlast listed: {windows:#?}\napp_server:\n{}", log_tail(server));
        }
    }
}

fn log_tail(server: &Server) -> String {
    let text = std::fs::read_to_string(server.dir.path().join("app_server.log")).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(30)..].join("\n")
}

/// The window titled `title`, once `done` holds for it.
fn window_once(server: &Server, title: &str, what: &str, done: impl Fn(&WindowInfo) -> bool) -> WindowInfo {
    let found = |windows: &[WindowInfo]| windows.iter().find(|w| w.title == title && w.app_id.starts_with("olo.test.kit-unzoom-")).cloned();
    let windows = windows_once(server, &format!("{title} {what}"), |windows| found(windows).is_some_and(|w| done(&w)));
    found(&windows).unwrap()
}

fn content(w: &WindowInfo) -> (i32, i32) {
    let c = w.content.expect("a window on screen has its content's frame");
    (c.width, c.height)
}

/// Every display at `scale`, and the drag key Alt.
fn set_up(server: &Server, scale: f64) {
    let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
    settings.display.scale = scale;
    for output in settings.display.outputs.values_mut() {
        output.scale = None;
    }
    settings.keyboard.drag_windows = Some(DragKey::Alt);
    server.ask(Request::SetSettings { settings });
}

fn synthetic(server: &Server, events: Vec<SyntheticEvent>) {
    server.ask(Request::Synthetic { events });
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn automatic_text_on_a_virtual_display_follows_the_fractional_scale() {
    if let Ok(kind) = std::env::var(PROGRAM) {
        return program(&kind);
    }
    let server = Server::start();
    set_up(&server, 1.0);
    let _program = Program::start(&server, "automatic_text_on_a_virtual_display_follows_the_fractional_scale", "text");
    // wl_output reports 2 for each of the four larger scales. A
    // display without physical dimensions gets unhinted text at 2×.
    for scale in [1.0, 1.5, 2.0, 1.25, 1.75, 2.0, 1.0] {
        set_up(&server, scale);
        let prefix = format!("{scale} ");
        let windows = windows_once(&server, "the window's new scale", |windows| windows.iter().any(|w| w.title.starts_with(&prefix)));
        let window = windows.iter().find(|w| w.title.starts_with(&prefix)).unwrap();
        let expected = if scale < 2.0 { "Hinted" } else { "Unhinted" };
        assert_eq!(window.title, format!("{prefix}{expected}"));
    }
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn a_kit_window_unzoomed_with_no_size_comes_back_at_its_own_size() {
    if let Ok(kind) = std::env::var(PROGRAM) {
        return program(&kind);
    }
    let server = Server::start();
    set_up(&server, SCALES[0]);
    let mut program = Program::start(&server, "a_kit_window_unzoomed_with_no_size_comes_back_at_its_own_size", "unzoom");
    window_once(&server, "Own", "drawn", |w| !w.settling);
    // A child window over it: one the guide has no places for, which a
    // drag takes out of a zoom with no size given.
    program.tell("child");
    window_once(&server, "Child", "drawn", |w| !w.settling);
    let frame = Frame { x: 60, y: 60, width: 300, height: 230 };
    for scale in SCALES {
        set_up(&server, scale);
        let id = window_once(&server, "Child", "listed", |_| true).id;
        server.ask(Request::Place { id, frame });
        let own = content(&window_once(&server, "Child", "placed", |w| !w.settling && w.frame == Some(frame)));
        server.ask(Request::ToggleZoom { id });
        let zoomed = window_once(&server, "Child", "zoomed", |w| w.zoomed && !w.settling);
        assert_ne!(content(&zoomed), own, "at {scale}×: the zoom changed its size");
        // Dragged from inside with Alt held: unzoomed as it's taken away,
        // its size left to it.
        let c = zoomed.content.unwrap();
        let at = (f64::from(c.x + c.width / 2), f64::from(c.y + c.height / 2));
        synthetic(&server, vec![SyntheticEvent::Move { x: at.0, y: at.1 }, SyntheticEvent::Key { key: ALT, pressed: true }, SyntheticEvent::Button { button: BTN_LEFT, pressed: true }]);
        synthetic(&server, (1..=8).map(|i| SyntheticEvent::Move { x: at.0 + 2.5 * f64::from(i), y: at.1 + 1.25 * f64::from(i) }).collect());
        let back = window_once(&server, "Child", "unzoomed and drawn", |w| !w.zoomed && !w.settling);
        synthetic(&server, vec![SyntheticEvent::Button { button: BTN_LEFT, pressed: false }, SyntheticEvent::Key { key: ALT, pressed: false }]);
        assert_eq!(content(&back), own, "at {scale}×: unzoomed with no size, it came back at the zoom's size, not its own");
    }
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn a_kit_window_opened_full_screen_leaves_it_at_its_own_size() {
    if let Ok(kind) = std::env::var(PROGRAM) {
        return program(&kind);
    }
    let server = Server::start();
    for scale in SCALES {
        set_up(&server, scale);
        let mut program = Program::start(&server, "a_kit_window_opened_full_screen_leaves_it_at_its_own_size", "full");
        window_once(&server, "Full", "full screen and drawn", |w| w.fullscreen && !w.settling);
        program.tell("leave");
        let back = window_once(&server, "Full", "out of full screen and drawn", |w| !w.fullscreen && !w.settling);
        assert_eq!(content(&back), (300, 200), "at {scale}×: out of the full screen it opened in, it stayed screen-sized, not its own");
        drop(program);
        windows_once(&server, "Full to close", |windows| !windows.iter().any(|w| w.title == "Full"));
    }
}
