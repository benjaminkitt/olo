//! Deskbar's Close All reaches each of Olo's programs as one request
//! (`olo_close_group_v1`), end to end: two real kit programs on a
//! headless app_server, each this test's binary run again. One answers
//! with its own handler (`olo_interface::on_close_all_requested`) and
//! keeps its windows, as an app does when the person cancels its question
//! about unsaved work. The other has none, so each of its windows is asked
//! as its close box would ask it, and the one with unsaved work stays.

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

// (Its Wayland pump is for a test's own client in process; the programs
// here are the kit's, in processes of their own.)
#[allow(dead_code)]
mod headless;
use headless::Server;

/// The Wayland client type headless's pump is written for: this test has
/// none in process.
pub struct Client;

use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Instant,
};

use olo_interface::{Cx, Element, IntoElement as _, Styled as _, View, WindowId, WindowSpec, div};
use olo_protocol::{Event, EventKind, Reply, Request, WindowInfo};

/// Which program this binary runs as, when it runs as one.
const PROGRAM: &str = "OLO_CLOSE_ALL_PROGRAM";
/// What a program says, on its standard output. A program is this test
/// binary run again, so its own test harness writes there too, and that
/// harness's "test NAME ... " has no line end: the first thing the program
/// says comes on the end of that line.
const SAYS: &str = "close-all: ";

/// A window of a program's: says when it is asked to close, and keeps
/// unsaved work.
struct Note {
    title: &'static str,
    unsaved: bool,
}

impl View for Note {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }

    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        println!("{SAYS}{} {}", if self.unsaved { "kept" } else { "closing" }, self.title);
        !self.unsaved
    }
}

/// The program: two windows, and in `keeps` a handler of its own.
fn program(kind: &str) {
    let app_id = format!("olo.test.close-all-{kind}");
    olo_interface::run(&app_id, |app| {
        let titles = if kind == "keeps" { ["Draft 1", "Draft 2"] } else { ["Plain", "Unsaved"] };
        let windows: Vec<(WindowId, &'static str)> =
            titles.into_iter().map(|title| (app.open_window(WindowSpec::new(title, 240.0, 160.0), move |_| Note { title, unsaved: title == "Unsaved" }).id(), title)).collect();
        if kind == "keeps" {
            // (The person's Cancel: every window of the act stays.)
            olo_interface::on_close_all_requested(app, move |_, ids| {
                let named: Vec<&str> = ids.iter().filter_map(|id| windows.iter().find(|(w, _)| w == id).map(|(_, title)| *title)).collect();
                println!("{SAYS}asked about {}", named.join(", "));
            });
        }
    });
}

/// One of the programs, as the test drives it.
struct Program {
    deadline: Instant,
    child: Child,
    lines: mpsc::Receiver<String>,
    /// app_server's log, and the program's standard error: what a failure
    /// shows.
    logs: [std::path::PathBuf; 2],
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Program {
    fn start(server: &Server, kind: &str) -> Self {
        let dir = server.dir.path();
        let errors = dir.join(format!("{kind}.stderr"));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "close_all_reaches_each_kit_program_as_one_request", "--nocapture", "--test-threads=1"])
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
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&errors).unwrap())
            .spawn()
            .expect("start a kit program");
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some((_, said)) = line.split_once(SAYS)
                    && send.send(said.to_owned()).is_err()
                {
                    break;
                }
            }
        });
        Program { deadline: server.deadline, child, lines, logs: [dir.join("app_server.log"), errors] }
    }

    /// What the program says next.
    fn said(&mut self) -> String {
        self.lines.recv_timeout(self.deadline.saturating_duration_since(Instant::now())).unwrap_or_else(|_| {
            let tail = |path: &std::path::Path| {
                let text = std::fs::read_to_string(path).unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                lines[lines.len().saturating_sub(40)..].join("\n")
            };
            panic!("hit the hang guard waiting for a kit program to say what it did\napp_server:\n{}\nthe program:\n{}", tail(&self.logs[0]), tail(&self.logs[1]))
        })
    }
}

/// The windows listed once `done` holds for them, as app_server tells
/// them: no window is looked for on a timer.
fn windows_once(server: &Server, done: impl Fn(&[WindowInfo]) -> bool) -> Vec<WindowInfo> {
    let mut events = server.ipc().into_events_of(&[EventKind::Windows]).unwrap();
    let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no window list") };
    if done(&windows) {
        return windows;
    }
    loop {
        match events.next().expect("app_server's events ended").expect("hit the hang guard waiting for the windows to change") {
            Event::WindowsChanged { windows } if done(&windows) => return windows,
            _ => {}
        }
    }
}

fn listed(windows: &[WindowInfo], title: &str) -> bool {
    windows.iter().any(|w| w.title == title && w.app_id.starts_with("olo.test.close-all-"))
}

#[test]
#[ignore = "live: two kit programs on a headless app_server"]
fn close_all_reaches_each_kit_program_as_one_request() {
    if let Ok(kind) = std::env::var(PROGRAM) {
        return program(&kind);
    }
    let server = Server::start();
    let mut keeps = Program::start(&server, "keeps");
    let mut plain = Program::start(&server, "plain");
    let titles = ["Draft 1", "Draft 2", "Plain", "Unsaved"];
    let windows = windows_once(&server, |windows| titles.iter().all(|t| listed(windows, t)));
    let id = |title: &str| windows.iter().find(|w| w.title == title).unwrap().id;

    // A workspace's Close All, the two programs' windows mixed.
    server.ask(Request::CloseAll { ids: vec![id("Draft 2"), id("Plain"), id("Draft 1"), id("Unsaved")] });
    assert_eq!(keeps.said(), "asked about Draft 2, Draft 1", "the program's handler was given both its windows, at once, in the act's order");
    let mut each = [plain.said(), plain.said()];
    each.sort();
    assert_eq!(each, ["closing Plain", "kept Unsaved"], "without a handler, each window was asked as its close box asks");
    let left = windows_once(&server, |windows| !listed(windows, "Plain"));
    assert!(["Draft 1", "Draft 2", "Unsaved"].iter().all(|t| listed(&left, t)), "the kept windows closed: {left:?}");

    // A close of one window goes to that window alone, not to the
    // program's Close All handler.
    server.ask(Request::Close { id: id("Draft 1") });
    assert_eq!(keeps.said(), "closing Draft 1");
}
