//! A kit program raises several of its windows as one act
//! (`olo_interface::RaiseGroup`, olo-raise-group-v1), end to end: a real
//! kit program on a headless app_server, this test's binary run again
//! under a name of Olo's own programs. What can go wrong between the
//! program's loopers and its display thread happens in it: a group made
//! and dropped before the program runs; windows added the moment they are
//! opened, before their loopers have opened them; a new window with a
//! place, which opens behind; a place given out and dropped unused;
//! windows nothing shows, opened with a place or added; windows whose
//! making fails; and a place of a group made before the act's, used only
//! after the act was raised. The act still comes up in order, the first
//! in front with the keyboard, and neither the window that opened behind
//! nor the late one is given it. The same binary under its own name, not
//! one of Olo's, isn't offered the protocol.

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
    io::{BufRead, BufReader, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::Instant,
};

use olo_interface::{Cx, Element, IntoElement as _, RaiseGroup, Styled as _, View, WindowKind, WindowSpec, div};
use olo_protocol::{Event, EventKind, Reply, Request, WindowInfo};

/// Set when this binary runs as the program.
const PROGRAM: &str = "OLO_RAISE_GROUP_PROGRAM";
/// What the program says, on its standard output. The program is this
/// test binary run again, so its own test harness writes there too, and
/// that harness's "test NAME ... " has no line end: the first thing the
/// program says comes on the end of that line.
const SAYS: &str = "raise-group: ";
/// More acts than app_server keeps waiting for one program (64): a group
/// left waiting by each would leave none for the real act.
const FAILED_ACTS: usize = 65;

/// A folder window: says when it gets the keyboard and when it is asked
/// to close.
struct Folder {
    title: &'static str,
}

impl View for Folder {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }

    fn window_activated(&mut self, active: bool, _: &mut Cx<Self>) {
        if active {
            println!("{SAYS}activated {}", self.title);
        }
    }

    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        println!("{SAYS}closing {}", self.title);
        true
    }
}

fn folder(title: &'static str) -> impl FnOnce(&mut Cx<Folder>) -> Folder + Send + 'static {
    move |_| Folder { title }
}

/// The program.
fn program() {
    // A group made, a place given out, a place dropped and the group
    // dropped, all before the program runs: nothing of it asks for the
    // display yet (one asked for now has no compositor, and run() would
    // refuse it).
    let mut early = RaiseGroup::new();
    let early_place = early.place();
    drop(early.place());
    drop(early);
    olo_interface::run("olo.test.raise-group", move |app| {
        app.open_window(WindowSpec { raise_group: Some(early_place), ..WindowSpec::new("Early", 240.0, 160.0) }, folder("Early"));

        // Acts whose one window fails as it is made, each counted first:
        // its place settled once, its group done and let go.
        for _ in 0..FAILED_ACTS {
            let mut act = RaiseGroup::new();
            let place = act.place();
            drop(act);
            let broken = WindowSpec { kind: WindowKind::LayerShell, layer_shell: None, raise_group: Some(place), ..WindowSpec::new("Broken", 240.0, 160.0) };
            app.open_window(broken, folder("Broken"));
        }

        // A group made before the act's, its one place kept and used only
        // when the test says, after the act was raised.
        let mut older = RaiseGroup::new();
        let late = older.place();
        drop(older);
        thread::spawn(move || {
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).is_ok() && line.trim() == "late" {
                olo_interface::open_window(WindowSpec { raise_group: Some(late), ..WindowSpec::new("Late", 240.0, 160.0) }, folder("Late"));
            }
        });

        let mut act = RaiseGroup::new();
        // Added the moment they are opened, before their loopers have
        // opened them.
        let a = app.open_window(WindowSpec::new("Folder A", 240.0, 160.0), folder("Folder A"));
        let b = app.open_window(WindowSpec::new("Folder B", 240.0, 160.0), folder("Folder B"));
        act.add(&a);
        act.add(&b);
        // A new window with a place: it opens behind.
        let c = WindowSpec { raise_group: Some(act.place()), ..WindowSpec::new("Folder C", 240.0, 160.0) };
        app.open_window(c, folder("Folder C"));
        // A place given out and never used.
        drop(act.place());
        // Windows nothing shows: one opened with a place, one added.
        let offscreen = |title: &'static str| WindowSpec { kind: WindowKind::Offscreen { scale_hundredths: 100 }, ..WindowSpec::new(title, 240.0, 160.0) };
        app.open_window(WindowSpec { raise_group: Some(act.place()), ..offscreen("Picture") }, folder("Picture"));
        let snapshot = app.open_window(offscreen("Snapshot"), folder("Snapshot"));
        act.add(&snapshot);
        // A window refused as it is asked for.
        let elsewhere = WindowSpec {
            kind: WindowKind::LayerShell,
            layer_shell: Some(olo_interface::LayerShellOptions {
                layer: olo_interface::LayerShellLayer::Top,
                anchor: (true, false, false, false),
                exclusive_zone: 0,
                margin: (0, 0, 0, 0),
                keyboard: olo_interface::LayerKeyboard::None,
                namespace: "elsewhere".into(),
                output: Some("NOWHERE-1".into()),
            }),
            raise_group: Some(act.place()),
            ..WindowSpec::new("Elsewhere", 240.0, 160.0)
        };
        app.open_window(elsewhere, folder("Elsewhere"));
    });
}

/// A program that isn't one of Olo's own, straight on app_server's
/// socket: says which globals it was offered.
fn outsider() {
    use wayland_client::{Connection, Dispatch, QueueHandle, protocol::wl_registry};
    struct Offered(Vec<String>);
    impl Dispatch<wl_registry::WlRegistry, ()> for Offered {
        fn event(offered: &mut Self, _: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            if let wl_registry::Event::Global { interface, .. } = event {
                offered.0.push(interface);
            }
        }
    }
    let connection = Connection::connect_to_env().expect("app_server's socket");
    let mut queue = connection.new_event_queue();
    let _registry = connection.display().get_registry(&queue.handle(), ());
    let mut offered = Offered(Vec::new());
    queue.roundtrip(&mut offered).expect("app_server's globals");
    let has = |name: &str| offered.0.iter().any(|i| i == name);
    println!("{SAYS}offered wl_compositor {}, olo_raise_group_manager_v1 {}", has("wl_compositor"), has("olo_raise_group_manager_v1"));
}

/// This test's binary under a name of Olo's own programs (olo-…), in the
/// test's own folder: a hard link, or a copy where that folder is on
/// another file system.
fn as_olo_program(server: &Server) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let path = server.dir.path().join("olo-test-raise-group");
    match std::fs::hard_link(&exe, &path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            std::fs::copy(&exe, &path).expect("copy this test's binary");
        }
        Err(e) => panic!("link this test's binary under an Olo name: {e}"),
    }
    path
}

/// The program, as the test drives it.
struct Program {
    deadline: Instant,
    child: Child,
    stdin: Option<ChildStdin>,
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
    /// This test's binary at `exe`, run as `role` ("act" or "outsider").
    fn start(server: &Server, exe: &Path, role: &str) -> Self {
        let dir = server.dir.path();
        let errors = dir.join(format!("{role}.stderr"));
        let mut child = Command::new(exe)
            .args(["--ignored", "--exact", "a_kit_program_raises_its_windows_as_one_act", "--nocapture", "--test-threads=1"])
            .env_clear()
            .env(PROGRAM, role)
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
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&errors).unwrap())
            .spawn()
            .expect("start the kit program");
        let stdin = child.stdin.take();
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
        Program { deadline: server.deadline, child, stdin, lines, logs: [dir.join("app_server.log"), errors] }
    }

    /// Tells the program `line`, on its standard input.
    fn tell(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("the program's standard input");
        writeln!(stdin, "{line}").and_then(|()| stdin.flush()).expect("tell the program");
    }

    /// What the program says next.
    fn said(&mut self) -> String {
        self.lines
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| panic!("hit the hang guard waiting for the kit program to say what it did\n{}", self.tails()))
    }

    fn tails(&self) -> String {
        let tail = |path: &std::path::Path| {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(40)..].join("\n")
        };
        format!("app_server:\n{}\nthe program:\n{}", tail(&self.logs[0]), tail(&self.logs[1]))
    }
}

/// The windows, each with its place in the stack, once `done` holds for
/// them: listed again each time app_server says they changed, never on a
/// timer.
fn windows_once(server: &Server, program: &Program, done: impl Fn(&[WindowInfo]) -> bool) -> Vec<WindowInfo> {
    let mut events = server.ipc().into_events_of(&[EventKind::Windows]).unwrap();
    let list = || {
        let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no window list") };
        windows
    };
    let mut last = list();
    while !done(&last) {
        match events.next() {
            Some(Ok(Event::WindowsChanged { .. })) => last = list(),
            Some(Ok(_)) => {}
            // (The stream ends, or errs, at the hang guard.)
            Some(Err(_)) | None => panic!("hit the hang guard waiting for the act; the program's windows on screen, front first: {:?}\n{}", folders(&last), program.tails()),
        }
    }
    last
}

/// The program's windows on screen, front first, by title.
fn folders(windows: &[WindowInfo]) -> Vec<&str> {
    let mut on_screen: Vec<(u32, &str)> = windows.iter().filter(|w| w.app_id == "olo.test.raise-group").filter_map(|w| Some((w.stack?, w.title.as_str()))).collect();
    on_screen.sort();
    on_screen.into_iter().map(|(_, title)| title).collect()
}

/// Whether the window titled `title` has the keyboard.
fn has_keyboard(windows: &[WindowInfo], title: &str) -> bool {
    windows.iter().any(|w| w.title == title && w.focused)
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn a_kit_program_raises_its_windows_as_one_act() {
    match std::env::var(PROGRAM).as_deref() {
        Ok("outsider") => return outsider(),
        Ok(_) => return program(),
        Err(_) => {}
    }
    let server = Server::start();
    let mut outside = Program::start(&server, &std::env::current_exe().unwrap(), "outsider");
    assert_eq!(outside.said(), "offered wl_compositor true, olo_raise_group_manager_v1 false", "a program not of Olo's own was offered the protocol\n{}", outside.tails());

    let mut program = Program::start(&server, &as_olo_program(&server), "act");
    let raised = |windows: &[WindowInfo]| folders(windows).starts_with(&["Folder A", "Folder B", "Folder C"]) && has_keyboard(windows, "Folder A");
    windows_once(&server, &program, raised);
    // The older group's place used now: Late opens behind Folder A,
    // without the keyboard, and the act stays as it was.
    program.tell("late");
    let late = |windows: &[WindowInfo]| folders(windows).starts_with(&["Folder A", "Late", "Folder B", "Folder C"]) && has_keyboard(windows, "Folder A");
    let windows = windows_once(&server, &program, late);
    assert!(folders(&windows).contains(&"Early"), "the window of the group made before the program ran didn't open\n{}", program.tails());

    // Neither Folder C, which opened behind, nor Late ever had the
    // keyboard. Each runs on a looper of its own, and its close comes
    // after anything it heard before, so both closes are waited for.
    for title in ["Folder C", "Late"] {
        let id = windows.iter().find(|w| w.title == title).unwrap().id;
        server.ask(Request::Close { id });
    }
    let closed = |heard: &[String]| ["closing Folder C", "closing Late"].iter().all(|close| heard.iter().any(|line| line == close));
    let mut heard = Vec::new();
    while !closed(&heard) {
        heard.push(program.said());
    }
    assert!(!heard.iter().any(|line| line == "activated Folder C" || line == "activated Late"), "a window kept from the keyboard had it: {heard:?}\n{}", program.tails());
}
