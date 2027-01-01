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
//! one of Olo's, isn't offered the protocol. An alert that closes with the
//! window it names as its parent (Tracker's bottom alert of a reveal)
//! closes with the one it names last, whichever order the change of
//! parent and the closes reach the display thread in.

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
    time::{Duration, Instant},
};

use olo_interface::{Cx, Element, IntoElement as _, RaiseGroup, RaisePlace, Styled as _, View, WindowHandle, WindowKind, WindowSpec, div};
use olo_protocol::{Event, EventKind, Reply, Request, WindowInfo};

/// Set when this binary runs as the program.
const PROGRAM: &str = "OLO_RAISE_GROUP_PROGRAM";
/// What the program says, on its standard output. The program is this
/// test binary run again, so its own test harness writes there too, and
/// that harness's "test NAME ... " has no line end: the first thing the
/// program says comes on the end of that line.
const SAYS: &str = "raise-group: ";
/// How long the program waits for a step it is told comes: it only ends
/// a broken test.
const STEP_GUARD: Duration = Duration::from_secs(60);
/// More acts than app_server keeps waiting for one program (64): a group
/// left waiting by each would leave none for the real act.
const FAILED_ACTS: usize = 65;

/// A folder window: says when it gets the keyboard, when it is asked
/// to close and when it has gone (running `gone` then, on its looper).
struct Folder {
    title: &'static str,
    gone: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for Folder {
    fn drop(&mut self) {
        println!("{SAYS}dropped {}", self.title);
        if let Some(gone) = self.gone.take() {
            gone();
        }
    }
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
    move |_| Folder { title, gone: None }
}

/// The chain programs ("chain-…"): folders L and H, and alert M opened
/// over L that closes with the window it names as its parent
/// (`WindowSpec::closes_with_parent`), then M given H in an act
/// (`RaiseGroup::add_chain_over`), in the order the role says.
fn chain(role: String) {
    olo_interface::run("olo.test.raise-group", move |app| {
        let h = app.open_window(WindowSpec::new("Folder H", 240.0, 160.0), folder("Folder H"));
        // (L's `gone` is set once M is known.)
        let (on_l_gone, l_gone) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let l = app.open_window(WindowSpec::new("Folder L", 240.0, 160.0), move |_: &mut Cx<Folder>| Folder { title: "Folder L", gone: Some(Box::new(move || l_gone.recv().map_or((), |f| f()))) });
        let (send, opened) = mpsc::channel();
        l.with(move |cx| {
            let spec = WindowSpec { kind: WindowKind::Floating, dialog: Some(olo_interface::Dialog::Modal), closes_with_parent: true, ..WindowSpec::new("Alert M", 200.0, 100.0) };
            let m = cx.open_window_here(spec, folder("Alert M")).map(|m| m.handle(cx));
            let _ = send.send(m);
        });
        thread::spawn(move || {
            let m: WindowHandle<Folder> = opened.recv().ok().flatten().expect("M opened over L");
            let step = |m: &WindowHandle<Folder>, h: &WindowHandle<Folder>, then: Box<dyn FnOnce(bool) + Send>| {
                let mut act = RaiseGroup::new();
                RaiseGroup::add_chain_over(vec![(act.place(), m.clone())], Some(h), || true, then);
            };
            // Once the display thread has taken L away: whether M is
            // still open, heard on M's looper after any close posted to
            // it then.
            let after_l = |m: WindowHandle<Folder>, then: Box<dyn FnOnce() + Send>| -> Box<dyn FnOnce() + Send> {
                Box::new(move || {
                    let none: Vec<(RaisePlace, WindowHandle<Folder>)> = Vec::new();
                    RaiseGroup::add_chain_over(none, None::<&WindowHandle<Folder>>, || true, move |_| {
                        m.update(|_, _| println!("{SAYS}M here"));
                        then();
                    });
                })
            };
            match role.as_str() {
                // H given, then L closed: M stays; H closed: M closes.
                "chain-after" => {
                    let (done, stepped) = mpsc::channel();
                    step(
                        &m,
                        &h,
                        Box::new(move |given| {
                            println!("{SAYS}stepped {given}");
                            let _ = done.send(());
                        }),
                    );
                    let _ = stepped.recv();
                    let close_h = h.clone();
                    let _ = on_l_gone.send(after_l(m, Box::new(move || close_h.close())));
                    l.close();
                }
                // H's looper held, so its step is still to come when L
                // closes: M closes with L. L's end holds its looper, M's
                // too, till the step is done, so the step reaches the
                // display thread while M's close waits on that looper, and
                // gives M no parent.
                "chain-pending" => {
                    let (release, held) = mpsc::channel::<()>();
                    h.update(move |_, _| {
                        let _ = held.recv();
                    });
                    let (done, stepped) = mpsc::channel();
                    step(
                        &m,
                        &h,
                        Box::new(move |given| {
                            println!("{SAYS}stepped {given}");
                            let _ = done.send(());
                        }),
                    );
                    let check = after_l(m, Box::new(|| {}));
                    let _ = on_l_gone.send(Box::new(move || {
                        let _ = release.send(());
                        let _ = stepped.recv_timeout(STEP_GUARD);
                        check();
                    }));
                    l.close();
                }
                // U opened over M, M's own, then L closed with its looper
                // held from its end till told to go on: M's close, posted
                // to that looper, waits, and so does U's with it.
                "chain-close" => {
                    let (sent, opened_u) = mpsc::channel();
                    m.with(move |cx| {
                        let spec = WindowSpec { kind: WindowKind::Floating, dialog: Some(olo_interface::Dialog::Modal), ..WindowSpec::new("Alert U", 160.0, 80.0) };
                        let _ = sent.send(cx.open_window_here(spec, folder("Alert U")).is_some());
                    });
                    assert_eq!(opened_u.recv_timeout(STEP_GUARD), Ok(true), "U opened over M");
                    let mut line = String::new();
                    if std::io::stdin().read_line(&mut line).is_ok() && line.trim() == "close L" {
                        let _ = on_l_gone.send(Box::new(|| {
                            let mut line = String::new();
                            let _ = std::io::stdin().read_line(&mut line);
                        }));
                        l.close();
                    }
                }
                // H closed before the step: M is added all the same, with
                // the act, and still closes with L.
                "chain-gone" => {
                    h.close();
                    let (done, stepped) = mpsc::channel();
                    step(
                        &m,
                        &h,
                        Box::new(move |given| {
                            println!("{SAYS}stepped {given}");
                            let _ = done.send(());
                        }),
                    );
                    let _ = stepped.recv();
                    let mut line = String::new();
                    if std::io::stdin().read_line(&mut line).is_ok() && line.trim() == "close L" {
                        let _ = on_l_gone.send(Box::new(|| {}));
                        l.close();
                    }
                }
                other => panic!("no chain program {other}"),
            }
        });
    });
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
        // Viewer reserves the active file's place before adding the
        // other documents. These windows may reach the display in any order.
        let front = act.place();
        act.add(&b);
        front.add(&a);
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
                output_arrival: None,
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
    /// This test's binary at `exe`, run as `role`.
    fn start(server: &Server, exe: &Path, role: &str) -> Self {
        let dir = server.dir.path();
        let errors = dir.join(format!("{role}.stderr"));
        let test = match role {
            "delayed-layer" => "a_delayed_layer_cannot_cover_a_replacement_display",
            _ if role.starts_with("chain") => "an_alert_closes_with_the_window_it_names_last",
            _ => "a_kit_program_raises_its_windows_as_one_act",
        };
        let mut child = Command::new(exe)
            .args(["--ignored", "--exact", test, "--nocapture", "--test-threads=1"])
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

/// What the program says until it has said every one of `wanted`.
fn until(program: &mut Program, wanted: &[&str]) -> Vec<String> {
    let mut heard: Vec<String> = Vec::new();
    while !wanted.iter().all(|w| heard.iter().any(|h| h == w)) {
        heard.push(program.said());
    }
    heard
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn an_alert_closes_with_the_window_it_names_last() {
    if let Ok(role) = std::env::var(PROGRAM) {
        return chain(role);
    }
    let server = Server::start();
    let exe = as_olo_program(&server);
    let at = |heard: &[String], line: &str| heard.iter().position(|h| h == line);

    // M given H, then L closed: M stays open over H; H closed: M closes.
    let mut program = Program::start(&server, &exe, "chain-after");
    let heard = until(&mut program, &["dropped Alert M", "dropped Folder H"]);
    assert!(at(&heard, "stepped true").is_some(), "M wasn't given H: {heard:?}\n{}", program.tails());
    assert!(at(&heard, "M here").is_some_and(|here| here < at(&heard, "dropped Alert M").unwrap()), "M closed with L, the window it no longer named: {heard:?}\n{}", program.tails());
    drop(program);

    // L closed while H's step waits on H's looper: M closes with L, and
    // the step, done while M's close is on its way, gives it no parent.
    let mut program = Program::start(&server, &exe, "chain-pending");
    let heard = until(&mut program, &["dropped Alert M"]);
    assert!(at(&heard, "M here").is_none(), "M stayed open when L, the window it named, closed: {heard:?}\n{}", program.tails());
    assert!(at(&heard, "stepped false").is_some_and(|s| s < at(&heard, "dropped Alert M").unwrap()), "M, closing with L, was given H: {heard:?}\n{}", program.tails());
    drop(program);

    // H closed before the step: M is added to the act all the same and
    // given no parent, so it stays over L and closes with it.
    let mut program = Program::start(&server, &exe, "chain-gone");
    until(&mut program, &["stepped false"]);
    windows_once(&server, &program, |windows| folders(windows) == ["Alert M", "Folder L"]);
    program.tell("close L");
    until(&mut program, &["dropped Alert M"]);
    drop(program);

    // M, and U over it (M's own), go with L, in the same display-thread
    // task as L, while their looper is still held (in L's end): they
    // don't wait for its turn. (app_server reads each end as it comes, so
    // a listing can fall between L's and theirs: the design review allows
    // that for a frame or two, 2026-12-19, the H-closed record.)
    let mut program = Program::start(&server, &exe, "chain-close");
    windows_once(&server, &program, |windows| ["Alert U", "Alert M", "Folder L"].iter().all(|t| folders(windows).contains(t)));
    program.tell("close L");
    let windows = windows_once(&server, &program, |windows| !["Folder L", "Alert M", "Alert U"].iter().any(|t| folders(windows).contains(t)));
    assert_eq!(folders(&windows), ["Folder H"], "H went with L\n{}", program.tails());
    program.tell("go on");
    until(&mut program, &["dropped Alert U", "dropped Alert M"]);
}

#[test]
#[ignore = "live: a kit program on a headless app_server"]
fn a_delayed_layer_cannot_cover_a_replacement_display() {
    if std::env::var(PROGRAM).as_deref() == Ok("delayed-layer") {
        return olo_interface::run("olo.test.delayed-layer", |app| {
            let root = app.open_window(WindowSpec { kind: WindowKind::Offscreen { scale_hundredths: 100 }, ..WindowSpec::new("Waiting", 1.0, 1.0) }, folder("Waiting"));
            let arrival = |name: &str| olo_interface::display_arrivals().into_iter().find(|(n, _)| n.as_deref() == Some(name)).map(|(_, id)| id);
            let layer = |name: &str, id| {
                olo_kit::WindowOptions::new("Picture", 1.0, 1.0).layer("test-picture", olo_interface::LayerShellLayer::Overlay, (true, true, true, true)).layer_options(|l| {
                    l.output = Some(name.to_owned());
                    l.output_arrival = Some(id);
                })
            };
            // The pictures are ready. Delay opening their layers until
            // the second display comes back under its original name.
            let other = layer("HEADLESS-1", arrival("HEADLESS-1").unwrap());
            let old = arrival("HEADLESS-2").unwrap();
            let delayed = layer("HEADLESS-2", old);
            let once = std::sync::Once::new();
            olo_interface::on_displays_changed(move || {
                let Some(current) = arrival("HEADLESS-2").filter(|id| *id != old) else { return };
                once.call_once(|| {
                    let fresh = layer("HEADLESS-2", current);
                    let (other, delayed) = (other.clone(), delayed.clone());
                    root.with(move |cx| {
                        let mut show = |options| olo_kit::open_window_here(cx, options, folder("Picture")).is_some();
                        println!("{SAYS}opened {} {} {}", show(delayed), show(other), show(fresh));
                    });
                });
            });
            println!("{SAYS}waiting");
        });
    }
    let server = Server::with_screens("800x600,800x600", &[]);
    let mut program = Program::start(&server, &as_olo_program(&server), "delayed-layer");
    until(&mut program, &["waiting"]);
    for plugged in [false, true] {
        server.ask(Request::PlugDisplay { name: "HEADLESS-2".into(), plugged });
    }
    assert_eq!(program.said(), "opened false true true", "only the surviving and new displays may show their pictures");
}
