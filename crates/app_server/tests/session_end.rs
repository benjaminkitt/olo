//! Log Out, Restart and Shut Down ask every program before the session
//! ends (olo-session-end-v1, app_server's session_end.rs), end to end on
//! a headless app_server. Kit programs, each this test's binary run
//! again, answer as the test tells them on their standard input; a
//! program from outside Olo (a plain Wayland client, the same binary) is
//! asked by a close of its window. The test follows the act as Deskbar
//! does (`Event::SessionEnding`) and answers its notice's buttons. What it
//! checks is what a person would meet: a program asked out of turn, a
//! session that ends while a program still has unsaved work, a program
//! that never answers holding the session for good, and a crash that
//! leaves the act waiting.

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

// (Its Wayland pump is for a test's own client in process; the programs
// here run in processes of their own.)
#[allow(dead_code)]
mod headless;
use headless::Server;

/// The Wayland client type headless's pump is written for: this test has
/// none in process.
pub struct Client;

use std::{
    io::{BufRead, BufReader, Write as _},
    os::fd::AsFd as _,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Instant,
};

use olo_interface::{Cx, Element, IntoElement as _, SessionEndEvent, Styled as _, View, WindowSpec, div};
use olo_protocol::{Event, EventKind, Reply, Request, SessionEndState, SessionEndWhy, SessionEnding, Waiting, WindowInfo};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// Which program this binary runs as, when it runs as one.
const PROGRAM: &str = "OLO_SESSION_END_PROGRAM";
/// What a program says, on its standard output. A program is this test
/// binary run again, so its own test harness writes there too, and that
/// harness's "test NAME ... " has no line end: the first thing the
/// program says comes on the end of that line.
const SAYS: &str = "session-end: ";
/// The program from outside Olo.
const PLAIN: &str = "plain";
/// The same, but once its first window has been closed it opens another
/// on the same connection when the test tells it to ("open").
const PLAIN_AGAIN: &str = "plain-again";
const PLAIN_APP_ID: &str = "test.plain-editor";
/// A program of Olo's that binds the protocol itself, with a window, and
/// does to its managers what it is told ("rebind", "bind", "drop-asked").
const REBINDS: &str = "rebinds";
/// The same, but with no manager until it is told to bind one ("bind").
const BINDS_LATER: &str = "binds-later";
const REBINDS_APP_ID: &str = "test.rebinder";

/// Olo's protocol, as a program that binds it itself has it.
#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod olo_session_end {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-session-end-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../interface/protocols/olo-session-end-v1.xml");
}
use olo_session_end::olo_session_end_manager_v1::{self as manager, OloSessionEndManagerV1};

/// What the plain client does (`plain`).
#[derive(Clone, Copy, PartialEq)]
enum Plainly {
    /// One window, closed when it is asked to close.
    Once,
    /// The same, then another window on the same connection when told to.
    Again,
    /// [`REBINDS`].
    Rebinds,
    /// [`BINDS_LATER`].
    BindsLater,
}

fn app_id(name: &str) -> String {
    format!("olo.test.session-end-{name}")
}

fn title(name: &str) -> String {
    format!("{name} draft")
}

struct Blank;

impl View for Blank {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }
}

/// What a kit program knows of the act.
#[derive(Default)]
struct Asked {
    /// The act that asked it last.
    act: Option<olo_interface::SessionEnding>,
    /// The act it agreed to and hasn't changed since: asked again (the
    /// last check), it agrees at once, as an app with nothing changed
    /// does.
    agreed: Option<u32>,
}

/// A kit program with one window: says what it is told, and answers as
/// the test tells it to.
fn program(name: &str) {
    let window = title(name);
    // (The kit's own starts the program again to reconnect, as after an
    // upgrade: after the session ended, that would be a program left
    // waiting for a desktop that has gone.)
    olo_interface::on_compositor_lost(|| {
        println!("{SAYS}reconnecting");
        std::process::exit(1);
    });
    // (Two programs of one app: the twins.)
    let id = if name.starts_with("twin") { app_id("twin") } else { app_id(name) };
    // (One named "held" answers its last check as the test says, as the
    // first time.)
    let checks_itself = !name.starts_with("held");
    olo_interface::run(&id, move |app| {
        app.open_window(WindowSpec::new(window, 240.0, 160.0), |_| Blank);
        let asked: Arc<Mutex<Asked>> = Arc::default();
        let held = asked.clone();
        olo_interface::on_session_ending(app, move |_, event| {
            let mut asked = held.lock().unwrap();
            match event {
                SessionEndEvent::Ending { serial, why } if asked.agreed == Some(serial) && checks_itself => {
                    println!("{SAYS}checked {serial}");
                    olo_interface::SessionEnding::new(serial, why).agree();
                }
                SessionEndEvent::Ending { serial, why } => {
                    asked.act = Some(olo_interface::SessionEnding::new(serial, why));
                    println!("{SAYS}ending {serial} {why:?}");
                }
                SessionEndEvent::Cancelled { serial } => {
                    asked.agreed = None;
                    println!("{SAYS}cancelled {serial}");
                }
            }
        });
        thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                let mut asked = asked.lock().unwrap();
                let act = asked.act.expect("told to answer before it was asked");
                match line.as_str() {
                    "ask" => act.asking(),
                    "agree" => {
                        asked.agreed = Some(act.serial());
                        act.agree();
                    }
                    "refuse" => act.refuse(),
                    "withdraw" => {
                        asked.agreed = None;
                        act.withdraw();
                    }
                    other => panic!("no answer {other}"),
                }
            }
        });
    });
}

/// The program from outside Olo: one window, closed when it is asked to
/// close.
#[derive(Default)]
struct Plain {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    configured: bool,
    asked: bool,
    /// Olo's protocol's global, by its name.
    session_end: Option<u32>,
    /// The act it was last told of, the manager that told it, and the act
    /// it agreed to.
    ending: Option<u32>,
    asked_on: Option<OloSessionEndManagerV1>,
    agreed: Option<u32>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Plain {
    fn event(p: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => p.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_shm" => p.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => p.wm = Some(registry.bind(name, version.min(6), qh, ())),
                "olo_session_end_manager_v1" => p.session_end = Some(name),
                _ => {}
            }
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
    fn event(p: &mut Self, xdg: &xdg_surface::XdgSurface, event: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            p.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Plain {
    fn event(p: &mut Self, _: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Close = event {
            p.asked = true;
        }
    }
}

impl Dispatch<OloSessionEndManagerV1, ()> for Plain {
    fn event(p: &mut Self, m: &OloSessionEndManagerV1, event: manager::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let manager::Event::Ending { serial, why } = event else { return };
        // (Its last check: agreed at once, nothing having changed.)
        if p.agreed == Some(serial) {
            m.agreed(serial);
            return;
        }
        p.ending = Some(serial);
        p.asked_on = Some(m.clone());
        let why = match why {
            wayland_client::WEnum::Value(manager::Why::Restart) => "Restart",
            wayland_client::WEnum::Value(manager::Why::ShutDown) => "ShutDown",
            _ => "LogOut",
        };
        println!("{SAYS}ending {serial} {why}");
    }
}

delegate_noop!(Plain: ignore wl_compositor::WlCompositor);
delegate_noop!(Plain: ignore wl_shm::WlShm);
delegate_noop!(Plain: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Plain: ignore wl_buffer::WlBuffer);
delegate_noop!(Plain: ignore wl_surface::WlSurface);

/// [`Plainly::Again`]: once its window is closed, it opens another on
/// the same connection when told to on its standard input, and says so
/// once app_server has it. [`Plainly::Rebinds`], [`Plainly::BindsLater`]:
/// what it is told to do to its managers, said once app_server has it;
/// it answers on the one it bound last.
fn plain(how: Plainly) {
    use std::os::fd::AsRawFd as _;
    let conn = Connection::connect_to_env().expect("the test's Wayland display");
    let mut queue = conn.new_event_queue::<Plain>();
    let qh = queue.handle();
    let registry = conn.display().get_registry(&qh, ());
    let mut state = Plain::default();
    queue.roundtrip(&mut state).expect("the registry");
    let bind = |state: &Plain| {
        let name = state.session_end.expect("Olo's session-end protocol offered");
        registry.bind::<OloSessionEndManagerV1, _, _>(name, 1, &qh, ())
    };
    let mut managers: Vec<OloSessionEndManagerV1> = if how == Plainly::Rebinds { vec![bind(&state)] } else { Vec::new() };
    let (app_id, title) = if matches!(how, Plainly::Rebinds | Plainly::BindsLater) { (REBINDS_APP_ID, "Rebinder") } else { (PLAIN_APP_ID, "Plain") };
    let (Some(compositor), Some(shm), Some(wm)) = (state.compositor.clone(), state.shm.clone(), state.wm.clone()) else { panic!("app_server's Wayland globals") };
    let (w, h) = (240, 160);
    let file = tempfile::tempfile().expect("a file for the window's buffer");
    file.set_len((w * h * 4) as u64).unwrap();
    let pool = shm.create_pool(file.as_fd(), w * h * 4, &qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
    let open = |state: &mut Plain, queue: &mut wayland_client::EventQueue<Plain>| {
        let surface = compositor.create_surface(&qh, ());
        let xdg = wm.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_app_id(app_id.into());
        toplevel.set_title(title.into());
        surface.commit();
        state.configured = false;
        while !state.configured {
            queue.blocking_dispatch(state).expect("the first configure");
        }
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        (toplevel, xdg, surface)
    };
    let mut window = Some(open(&mut state, &mut queue));
    let (stdin, mut told) = (std::io::stdin(), String::new());
    let mut listening = how != Plainly::Once;
    // (Until app_server goes, or the test ends it.)
    loop {
        if queue.dispatch_pending(&mut state).is_err() {
            return;
        }
        if state.asked
            && let Some((toplevel, xdg, surface)) = window.take()
        {
            toplevel.destroy();
            xdg.destroy();
            surface.destroy();
            state.asked = false;
            let _ = conn.flush();
            println!("{SAYS}closed its window");
        }
        if conn.flush().is_err() {
            return;
        }
        let Some(guard) = queue.prepare_read() else { continue };
        let mut fds = [
            libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 },
            // (A negative descriptor is passed over.)
            libc::pollfd { fd: if listening { stdin.as_fd().as_raw_fd() } else { -1 }, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: two pollfds of this function's own, for as long as the
        // call.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            continue;
        }
        if fds[0].revents != 0 {
            if guard.read().is_err() {
                return;
            }
        } else {
            drop(guard);
        }
        if fds[1].revents != 0 {
            told.clear();
            if stdin.read_line(&mut told).unwrap_or(0) == 0 {
                listening = false;
            } else if told.trim() == "open" && window.is_none() {
                window = Some(open(&mut state, &mut queue));
                // (Shown by the time app_server answers.)
                queue.roundtrip(&mut state).expect("the window shown");
                println!("{SAYS}opened its window");
            } else if told.trim() == "rebind" && !managers.is_empty() {
                for old in managers.drain(..) {
                    old.destroy();
                }
                managers.push(bind(&state));
                queue.roundtrip(&mut state).expect("the manager bound again");
                println!("{SAYS}rebound");
            } else if told.trim() == "bind" {
                managers.push(bind(&state));
                queue.roundtrip(&mut state).expect("another manager bound");
                println!("{SAYS}bound");
            } else if told.trim() == "drop-asked"
                && let Some(asked) = state.asked_on.take()
            {
                managers.retain(|m| *m != asked);
                asked.destroy();
                queue.roundtrip(&mut state).expect("the manager let go of");
                println!("{SAYS}dropped");
            } else if let (Some(m), Some(serial)) = (managers.last(), state.ending) {
                match told.trim() {
                    "ask" => {
                        m.asking(serial);
                        queue.roundtrip(&mut state).expect("the question said to be up");
                        println!("{SAYS}asked");
                    }
                    "agree" => {
                        state.agreed = Some(serial);
                        m.agreed(serial);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// One of the programs, as the test drives it.
struct Program {
    deadline: Instant,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    /// app_server's log, and the program's standard error: what a failure
    /// shows.
    logs: [std::path::PathBuf; 2],
}

impl Drop for Program {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Program {
    /// Program `name`, run by the test `test`.
    fn start(server: &Server, test: &str, name: &str) -> Self {
        let dir = server.dir.path();
        let errors = dir.join(format!("{name}.stderr"));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", test, "--nocapture", "--test-threads=1"])
            .env_clear()
            .env(PROGRAM, name)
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
            .expect("start a program");
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take();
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
        Program { deadline: server.deadline, child: Some(child), stdin, lines, logs: [dir.join("app_server.log"), errors] }
    }

    fn failure(&self, what: &str) -> ! {
        let tail = |path: &std::path::Path| {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(40)..].join("\n")
        };
        panic!("hit the hang guard waiting for {what}\napp_server:\n{}\nthe program:\n{}", tail(&self.logs[0]), tail(&self.logs[1]))
    }

    /// What the program says next.
    fn said(&mut self) -> String {
        self.lines.recv_timeout(self.deadline.saturating_duration_since(Instant::now())).unwrap_or_else(|_| self.failure("a program to say what it was told"))
    }

    /// Tells the program how to answer.
    fn tell(&mut self, answer: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{answer}").unwrap();
        stdin.flush().unwrap();
    }

    /// Waits for the program to end.
    fn ended(&mut self) -> ExitStatus {
        let mut child = self.child.take().expect("a program that runs");
        let pid = child.id();
        let (send, status) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(child.wait());
        });
        match status.recv_timeout(self.deadline.saturating_duration_since(Instant::now())) {
            Ok(status) => status.unwrap(),
            Err(_) => {
                // (Ours, by its PID: the waiting thread reaps it.)
                // SAFETY: a plain signal to a child this test started.
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                self.failure("a program to end")
            }
        }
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
    windows.iter().any(|w| w.title == title)
}

/// The act as Deskbar follows it.
struct Acts {
    events: Box<dyn Iterator<Item = Result<Event, olo_protocol::ClientError>>>,
    /// app_server's log: what a failure shows.
    log: std::path::PathBuf,
    /// Each turn told so far, by its program and its number.
    turns: Vec<(String, u32)>,
}

impl Acts {
    fn follow(server: &Server) -> Self {
        Acts { events: Box::new(server.ipc().into_events_of(&[EventKind::SessionEnding]).unwrap()), log: server.dir.path().join("app_server.log"), turns: Vec::new() }
    }

    /// The next event of the acts, its turn counted.
    fn next(&mut self) -> Option<Result<Event, olo_protocol::ClientError>> {
        let event = self.events.next();
        if let Some(Ok(Event::SessionEnding { act: SessionEnding { state: SessionEndState::Asking { waiting: Some(w) }, .. } })) = &event
            && !self.turns.iter().any(|(_, t)| *t == w.turn)
        {
            self.turns.push((w.app_id.clone(), w.turn));
        }
        event
    }

    /// Waits until the act is in `state` (whatever its turn's number),
    /// and gives the state as told, turn and all: it may pass through
    /// other programs' turns on the way, but never ends otherwise.
    fn until(&mut self, serial: u32, why: SessionEndWhy, state: SessionEndState) -> SessionEndState {
        let mut seen = Vec::new();
        loop {
            let event = match self.next() {
                Some(Ok(event)) => event,
                end => {
                    let log = std::fs::read_to_string(&self.log).unwrap_or_default();
                    let said: Vec<&str> = log.lines().filter(|l| l.contains("session_end")).collect();
                    panic!("hit the hang guard waiting for act {serial} to be {state:?} ({end:?}); it was {seen:?}\napp_server:\n{}", said.join("\n"))
                }
            };
            let Event::SessionEnding { act } = event else { continue };
            let mut told = act.clone();
            if let SessionEndState::Asking { waiting: Some(w) } = &mut told.state {
                w.turn = 0;
            }
            if told == (SessionEnding { serial, why, state: state.clone() }) {
                return act.state;
            }
            assert!(matches!(act.state, SessionEndState::Asking { .. }), "the act went {:?} while the test waited for {state:?}", act.state);
            seen.push(act);
        }
    }
}

impl Acts {
    /// Waits for `app_id`'s `nth` turn in act `serial`, counting from the
    /// act's start: the act ending first fails the test.
    fn turn_of(&mut self, serial: u32, app_id: &str, nth: usize) {
        loop {
            if self.turns.iter().filter(|(a, _)| a == app_id).count() >= nth {
                return;
            }
            match self.next() {
                Some(Ok(Event::SessionEnding { act })) if act.serial == serial => match act.state {
                    SessionEndState::Asking { .. } => {}
                    state => panic!("the act went {state:?} before {app_id} was asked again"),
                },
                Some(Ok(_)) => {}
                end => panic!("hit the hang guard waiting for {app_id}'s turn ({end:?})"),
            }
        }
    }
}

fn waiting(name: &str, next: Option<&str>) -> SessionEndState {
    SessionEndState::Asking { waiting: Some(Waiting { turn: 0, app_id: name.into(), next: next.map(Into::into), unanswering: false, quit: false }) }
}

/// The programs' windows, `front` in front of the others.
fn open(server: &Server, titles: &[String], front: &str) {
    let windows = windows_once(server, |windows| titles.iter().all(|t| listed(windows, t)));
    let front = windows.iter().find(|w| w.title == front).unwrap().id;
    server.ask(Request::Activate { id: front });
}

#[test]
#[ignore = "live: kit programs and a plain Wayland client on a headless app_server"]
fn log_out_asks_every_program_in_turn_and_ends_when_all_agree() {
    const TEST: &str = "log_out_asks_every_program_in_turn_and_ends_when_all_agree";
    match std::env::var(PROGRAM).as_deref() {
        Ok(PLAIN) => return plain(Plainly::Once),
        Ok(name) => return program(name),
        Err(_) => {}
    }
    let server = Server::start();
    let mut back = Program::start(&server, TEST, "back");
    let mut front = Program::start(&server, TEST, "front");
    let mut plain = Program::start(&server, TEST, PLAIN);
    open(&server, &[title("back"), title("front"), "Plain".into()], &title("front"));
    let mut acts = Acts::follow(&server);
    let log_out = || server.ask(Request::EndSession { why: SessionEndWhy::LogOut, dry_run: false });

    // The front program first; its question names the next.
    log_out();
    assert_eq!(front.said(), "ending 1 LogOut", "the front program was asked first");
    front.tell("ask");
    acts.until(1, SessionEndWhy::LogOut, waiting(&app_id("front"), Some(&app_id("back"))));
    // Its Cancel: nothing ends, and nothing closes.
    front.tell("refuse");
    acts.until(1, SessionEndWhy::LogOut, SessionEndState::Cancelled { stopped: None });
    assert_eq!(front.said(), "cancelled 1");
    assert_eq!(back.said(), "cancelled 1", "a program not yet asked heard the act end too");
    let left = windows_once(&server, |_| true);
    assert!([title("back"), title("front"), "Plain".into()].iter().all(|t| listed(&left, t)), "a window closed on a cancelled log out: {left:?}");

    log_out();
    assert_eq!(front.said(), "ending 2 LogOut");
    front.tell("agree");
    assert_eq!(back.said(), "ending 2 LogOut", "the program behind was asked once the front one agreed");
    back.tell("ask");
    acts.until(2, SessionEndWhy::LogOut, waiting(&app_id("back"), Some(PLAIN_APP_ID)));
    // Edited after agreeing: asked again right after the program asked
    // now, before the program from outside Olo.
    front.tell("withdraw");
    acts.until(2, SessionEndWhy::LogOut, waiting(&app_id("back"), Some(&app_id("front"))));
    back.tell("agree");
    assert_eq!(front.said(), "ending 2 LogOut", "the program that withdrew was asked again");
    front.tell("agree");
    // The program from outside Olo, last: its window asked to close, and
    // the notice waits for it.
    assert_eq!(plain.said(), "closed its window");
    // Each that agreed, checked once more, and then the session ends.
    let mut checked = [back.said(), front.said()];
    checked.sort();
    assert_eq!(checked, ["checked 2", "checked 2"]);
    acts.until(2, SessionEndWhy::LogOut, SessionEndState::Ended);
    // Told the session ended before app_server went: each ends with it.
    assert!(front.ended().success() && back.ended().success(), "a program tried to reconnect after the session ended");
}

#[test]
#[ignore = "live: kit programs on a headless app_server"]
fn a_program_that_does_not_answer_can_be_ended_and_one_that_stops_cancels() {
    const TEST: &str = "a_program_that_does_not_answer_can_be_ended_and_one_that_stops_cancels";
    if let Ok(name) = std::env::var(PROGRAM) {
        return program(&name);
    }
    let server = Server::start();
    let mut after = Program::start(&server, TEST, "after");
    let mut silent = Program::start(&server, TEST, "silent");
    open(&server, &[title("after"), title("silent")], &title("silent"));
    let mut acts = Acts::follow(&server);
    // (A dry run: what a test desktop's Deskbar asks for, and the only
    // restart app_server takes from a program that isn't Deskbar.)
    let restart = || server.ask(Request::EndSession { why: SessionEndWhy::Restart, dry_run: true });
    // (A refusal is the server's error.)
    let quit = |serial: u32, turn: u32| server.ipc().request(&Request::EndUnanswering { serial, turn }).is_ok();

    restart();
    assert_eq!(silent.said(), "ending 1 Restart");
    // Nothing is ended before its wait is over (whichever turn is named),
    // nor anything but the program the act waits for.
    assert!((1..=3).all(|turn| !quit(1, turn)), "a program was ended before its wait was over");
    server.ask(Request::EndSessionWaitOver);
    let over = Waiting { turn: 0, app_id: app_id("silent"), next: Some(app_id("after")), unanswering: true, quit: true };
    let SessionEndState::Asking { waiting: Some(over) } = acts.until(1, SessionEndWhy::Restart, SessionEndState::Asking { waiting: Some(over) }) else { unreachable!() };
    assert!(!quit(1, over.turn + 1) && !quit(2, over.turn), "a program that wasn't being waited for was ended");
    assert!(quit(1, over.turn), "the program the act waited for couldn't be ended");
    assert!(!silent.ended().success(), "the program that didn't answer ended by a signal");
    // The act goes on with the next.
    assert_eq!(after.said(), "ending 1 Restart");
    after.tell("agree");
    assert_eq!(after.said(), "checked 1");
    // (Agreed, with no Deskbar following the act to ask the system: it
    // ends there.)
    acts.until(1, SessionEndWhy::Restart, SessionEndState::Cancelled { stopped: None });
    assert_eq!(after.said(), "cancelled 1");

    // A program that stops while it is asked: the act stops, and says
    // which.
    restart();
    assert_eq!(after.said(), "ending 2 Restart");
    drop(after);
    acts.until(2, SessionEndWhy::Restart, SessionEndState::Cancelled { stopped: Some(app_id("after")) });
}

/// A desktop that is not the computer's own session (a test desktop, an
/// agent's screen) never restarts or shuts the computer down: not when an
/// agent asks, and not when the power button is set to Restart or Shut
/// Down. No program is even asked.
#[test]
#[ignore = "live: a headless app_server"]
fn a_desktop_off_the_seat_never_restarts_or_shuts_down_the_computer() {
    use olo_protocol::SyntheticEvent;
    use olo_protocol::power_button::{PowerAction, PowerButton};
    /// evdev's KEY_POWER.
    const KEY_POWER: u32 = 116;
    let server = Server::start();
    for why in [SessionEndWhy::Restart, SessionEndWhy::ShutDown] {
        assert!(server.ipc().request(&Request::EndSession { why, dry_run: false }).is_err(), "{why:?} was taken up off the seat");
    }
    let mut told = server.ipc().into_events_of(&[EventKind::PowerButton]).unwrap();
    let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
    for action in [PowerAction::Restart, PowerAction::ShutDown] {
        // (No holds: the press and its let go are a press, however long
        // between them.)
        settings.keyboard.power_button = PowerButton { press: action, holds: Vec::new() };
        server.ask(Request::SetSettings { settings: settings.clone() });
        server.ask(Request::Synthetic { events: vec![SyntheticEvent::Key { key: KEY_POWER, pressed: true }, SyntheticEvent::Key { key: KEY_POWER, pressed: false }] });
        let event = told.next().expect("app_server's events ended").expect("the power button's event within the hang guard");
        assert!(matches!(event, Event::PowerButton { action: a, done: false } if a == action), "the power button set to {action:?} was done off the seat: {event:?}");
    }
    assert!(server.ipc().request(&Request::EndSessionWaitOver).is_err(), "an act was started off the seat");
}

/// A program that starts while the act waits for another is asked too,
/// before the session ends: before, the line was set when the act began,
/// and the session ended under a program that had never been asked,
/// with its unsaved work.
#[test]
#[ignore = "live: kit programs on a headless app_server"]
fn a_program_that_starts_during_the_act_is_asked_before_the_session_ends() {
    const TEST: &str = "a_program_that_starts_during_the_act_is_asked_before_the_session_ends";
    if let Ok(name) = std::env::var(PROGRAM) {
        return program(&name);
    }
    let server = Server::start();
    let mut first = Program::start(&server, TEST, "first");
    open(&server, &[title("first")], &title("first"));
    let mut acts = Acts::follow(&server);
    server.ask(Request::EndSession { why: SessionEndWhy::LogOut, dry_run: false });
    assert_eq!(first.said(), "ending 1 LogOut");
    first.tell("ask");
    acts.until(1, SessionEndWhy::LogOut, waiting(&app_id("first"), None));
    // (Started while the first one asks the person.)
    let mut late = Program::start(&server, TEST, "late");
    windows_once(&server, |windows| listed(windows, &title("late")));
    first.tell("agree");
    assert_eq!(late.said(), "ending 1 LogOut", "a program that started during the act was never asked");
    late.tell("agree");
    let mut checked = [first.said(), late.said()];
    checked.sort();
    assert_eq!(checked, ["checked 1", "checked 1"]);
    acts.until(1, SessionEndWhy::LogOut, SessionEndState::Ended);
}

/// A program from outside Olo whose window was closed, and which opens
/// another on the same connection while a program of Olo's has its last
/// check, is asked again: the session never ends with that window open.
/// After its third turn its window is left open and it is waited for, as
/// a program that doesn't answer is, its Quit offered once the wait is
/// over: one that opens a window each time would keep the act going.
#[test]
#[ignore = "live: a kit program and a plain Wayland client on a headless app_server"]
fn a_program_not_olos_that_opens_a_window_again_is_asked_again() {
    const TEST: &str = "a_program_not_olos_that_opens_a_window_again_is_asked_again";
    match std::env::var(PROGRAM).as_deref() {
        Ok(PLAIN_AGAIN) => return plain(Plainly::Again),
        Ok(name) => return program(name),
        Err(_) => {}
    }
    let server = Server::start();
    let mut held = Program::start(&server, TEST, "held");
    let mut plain = Program::start(&server, TEST, PLAIN_AGAIN);
    open(&server, &[title("held"), "Plain".into()], &title("held"));
    let mut acts = Acts::follow(&server);
    server.ask(Request::EndSession { why: SessionEndWhy::LogOut, dry_run: false });
    assert_eq!(held.said(), "ending 1 LogOut");
    held.tell("agree");
    for turn in 1..=3 {
        acts.turn_of(1, PLAIN_APP_ID, turn);
        assert_eq!(plain.said(), "closed its window");
        // Its last check: meanwhile, a window again on the same connection.
        assert_eq!(held.said(), "ending 1 LogOut", "the program that agreed was never checked again");
        plain.tell("open");
        assert_eq!(plain.said(), "opened its window");
        held.tell("agree");
    }
    acts.turn_of(1, PLAIN_APP_ID, 4);
    server.ask(Request::EndSessionWaitOver);
    let over = SessionEndState::Asking { waiting: Some(Waiting { turn: 0, app_id: PLAIN_APP_ID.into(), next: None, unanswering: false, quit: true }) };
    let SessionEndState::Asking { waiting: Some(w) } = acts.until(1, SessionEndWhy::LogOut, over) else { unreachable!() };
    server.ask(Request::EndUnanswering { serial: 1, turn: w.turn });
    // (It ends by its Quit, having said nothing since: its window was
    // never closed again. The one that agreed is checked once more.)
    plain.ended();
    let since = plain.lines.recv_timeout(plain.deadline.saturating_duration_since(Instant::now()));
    assert_eq!(since, Err(mpsc::RecvTimeoutError::Disconnected), "its window was closed on its fourth turn");
    assert_eq!(held.said(), "ending 1 LogOut");
    held.tell("agree");
    acts.until(1, SessionEndWhy::LogOut, SessionEndState::Ended);
}

/// A program of Olo's that lets go of its manager and binds another on
/// the same connection while it waits in line is asked on the new one:
/// the session never ends with it unasked. Before, it had been met as the
/// act began, and the line's end passed over the new manager.
#[test]
#[ignore = "live: a kit program and a Wayland client of Olo's protocol on a headless app_server"]
fn a_program_that_binds_its_manager_again_is_asked_on_the_new_one() {
    const TEST: &str = "a_program_that_binds_its_manager_again_is_asked_on_the_new_one";
    match std::env::var(PROGRAM).as_deref() {
        Ok(REBINDS) => return plain(Plainly::Rebinds),
        Ok(name) => return program(name),
        Err(_) => {}
    }
    let server = Server::start();
    let mut first = Program::start(&server, TEST, "first");
    let mut rebinds = Program::start(&server, TEST, REBINDS);
    open(&server, &[title("first"), "Rebinder".into()], &title("first"));
    let mut acts = Acts::follow(&server);
    server.ask(Request::EndSession { why: SessionEndWhy::LogOut, dry_run: false });
    assert_eq!(first.said(), "ending 1 LogOut");
    // (Its question up: the notice names each turn from now.)
    first.tell("ask");
    rebinds.tell("rebind");
    assert_eq!(rebinds.said(), "rebound");
    first.tell("agree");
    acts.turn_of(1, REBINDS_APP_ID, 1);
    assert_eq!(rebinds.said(), "ending 1 LogOut");
    rebinds.tell("agree");
    acts.until(1, SessionEndWhy::LogOut, SessionEndState::Ended);
}

/// A program of Olo's that lets go of the manager it was asked on, while
/// it holds another, has stopped before it answered: the act is
/// cancelled, naming it. Before, app_server counted only a program's last
/// manager going, and the act waited for good for an answer that wasn't
/// coming.
#[test]
#[ignore = "live: a Wayland client of Olo's protocol on a headless app_server"]
fn a_program_that_drops_the_manager_it_was_asked_on_cancels_the_act() {
    const TEST: &str = "a_program_that_drops_the_manager_it_was_asked_on_cancels_the_act";
    match std::env::var(PROGRAM).as_deref() {
        Ok(REBINDS) => return plain(Plainly::Rebinds),
        Ok(name) => return program(name),
        Err(_) => {}
    }
    let server = Server::start();
    let mut rebinds = Program::start(&server, TEST, REBINDS);
    open(&server, &["Rebinder".into()], "Rebinder");
    let mut acts = Acts::follow(&server);
    server.ask(Request::EndSession { why: SessionEndWhy::LogOut, dry_run: false });
    assert_eq!(rebinds.said(), "ending 1 LogOut");
    // (Its question up, so no wait runs out meanwhile.)
    rebinds.tell("ask");
    assert_eq!(rebinds.said(), "asked");
    rebinds.tell("bind");
    assert_eq!(rebinds.said(), "bound");
    rebinds.tell("drop-asked");
    assert_eq!(rebinds.said(), "dropped");
    acts.until(1, SessionEndWhy::LogOut, SessionEndState::Cancelled { stopped: Some(REBINDS_APP_ID.into()) });
}

/// A program not Olo's, waiting in line, that binds Olo's protocol before
/// its turn comes is asked on it, its windows left open. Before, the line
/// had it as a program not Olo's, and its window was closed.
#[test]
#[ignore = "live: a kit program and a Wayland client of Olo's protocol on a headless app_server"]
fn a_program_that_binds_the_protocol_while_in_line_is_asked_on_it() {
    const TEST: &str = "a_program_that_binds_the_protocol_while_in_line_is_asked_on_it";
    match std::env::var(PROGRAM).as_deref() {
        Ok(BINDS_LATER) => return plain(Plainly::BindsLater),
        Ok(name) => return program(name),
        Err(_) => {}
    }
    let server = Server::start();
    let mut first = Program::start(&server, TEST, "first");
    let mut binds = Program::start(&server, TEST, BINDS_LATER);
    open(&server, &[title("first"), "Rebinder".into()], &title("first"));
    let mut acts = Acts::follow(&server);
    server.ask(Request::EndSession { why: SessionEndWhy::LogOut, dry_run: false });
    assert_eq!(first.said(), "ending 1 LogOut");
    first.tell("ask");
    binds.tell("bind");
    assert_eq!(binds.said(), "bound");
    first.tell("agree");
    assert_eq!(binds.said(), "ending 1 LogOut", "a program that bound the protocol in line wasn't asked on it");
    binds.tell("agree");
    acts.until(1, SessionEndWhy::LogOut, SessionEndState::Ended);
}

/// The notice's Quit ends the program it was shown for, and nothing
/// else: two programs of one app, the first answering only after its
/// wait was over, and then the second not answering. The first one's
/// Quit, pressed late, ends neither.
#[test]
#[ignore = "live: kit programs on a headless app_server"]
fn a_late_quit_never_ends_another_program_of_the_same_app() {
    const TEST: &str = "a_late_quit_never_ends_another_program_of_the_same_app";
    if let Ok(name) = std::env::var(PROGRAM) {
        return program(&name);
    }
    let server = Server::start();
    let mut second = Program::start(&server, TEST, "twin-b");
    let mut first = Program::start(&server, TEST, "twin-a");
    open(&server, &[title("twin-a"), title("twin-b")], &title("twin-a"));
    let mut acts = Acts::follow(&server);
    server.ask(Request::EndSession { why: SessionEndWhy::Restart, dry_run: true });
    let twin = app_id("twin");
    assert_eq!(first.said(), "ending 1 Restart");
    server.ask(Request::EndSessionWaitOver);
    let over = SessionEndState::Asking { waiting: Some(Waiting { turn: 0, app_id: twin.clone(), next: Some(twin.clone()), unanswering: true, quit: true }) };
    let SessionEndState::Asking { waiting: Some(first_turn) } = acts.until(1, SessionEndWhy::Restart, over) else { unreachable!() };
    // (The first one's Quit, as the notice showed it then.)
    let first_quit = Request::EndUnanswering { serial: 1, turn: first_turn.turn };
    first.tell("agree");
    assert_eq!(second.said(), "ending 1 Restart");
    server.ask(Request::EndSessionWaitOver);
    let SessionEndState::Asking { waiting: Some(second_turn) } =
        acts.until(1, SessionEndWhy::Restart, SessionEndState::Asking { waiting: Some(Waiting { turn: 0, app_id: twin.clone(), next: None, unanswering: true, quit: true }) })
    else {
        unreachable!()
    };
    assert_ne!(first_turn.turn, second_turn.turn, "two turns of one act have one number");
    assert!(server.ipc().request(&first_quit).is_err(), "the first program's Quit, pressed late, was taken for the second");
    // (A Cancel of an act that is over changes nothing.)
    server.ask(Request::CancelEndSession { serial: 0 });
    second.tell("agree");
    let mut checked = [first.said(), second.said()];
    checked.sort();
    assert_eq!(checked, ["checked 1", "checked 1"], "a program was ended by another's Quit");
}

/// app_server's own programs (the lock screen, the screen saver) come
/// on a connection app_server made, which names app_server itself as
/// the process at the other end: the notice offers no Quit for one that
/// doesn't answer, which would have ended app_server, and the desktop
/// with it.
#[test]
#[ignore = "live: olo-lock on a headless app_server"]
fn a_program_app_server_started_itself_is_never_offered_to_quit() {
    let lock = std::path::Path::new(env!("CARGO_BIN_EXE_olo-app-server")).with_file_name("olo-lock");
    assert!(lock.is_file(), "missing olo-lock, run jato build -p olo-lock");
    let server = Server::start();
    let mut acts = Acts::follow(&server);
    server.ask(Request::Lock);
    // (Its process, by the folder this app_server gave it: started by the
    // time the request is answered.)
    // (Its bytes as they are: a folder's name need not be UTF-8.)
    let runtime = [b"XDG_RUNTIME_DIR=".as_slice(), std::os::unix::ffi::OsStrExt::as_bytes(server.dir.path().join("r").as_os_str())].concat();
    let pid = std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .find(|pid| {
            std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|e| e == lock)
                && std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| env.split(|b| *b == 0).any(|v| v == runtime.as_slice()))
        })
        .expect("the lock screen's process");
    // Dry runs until the lock screen is asked: it answers once it has
    // bound app_server's globals.
    let mut serial = 0;
    loop {
        serial += 1;
        server.ask(Request::EndSession { why: SessionEndWhy::LogOut, dry_run: true });
        let mut asked = false;
        loop {
            match acts.events.next() {
                Some(Ok(Event::SessionEnding { act })) if act.serial == serial => match act.state {
                    SessionEndState::Asking { .. } => asked = true,
                    _ => break,
                },
                Some(Ok(_)) => {}
                end => panic!("hit the hang guard waiting for act {serial} to end ({end:?})"),
            }
        }
        if asked {
            break;
        }
    }
    // (Let go again however the test ends: a lock screen left stopped
    // would outlive it.)
    struct Stopped(i32);
    impl Drop for Stopped {
        fn drop(&mut self) {
            // SAFETY: a plain signal to the lock screen this test's own
            // app_server started, by its PID.
            unsafe { libc::kill(self.0, libc::SIGCONT) };
        }
    }
    // SAFETY: as above.
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let stopped = Stopped(pid);
    server.ask(Request::EndSession { why: SessionEndWhy::LogOut, dry_run: true });
    server.ask(Request::EndSessionWaitOver);
    let waiting = loop {
        match acts.events.next() {
            Some(Ok(Event::SessionEnding { act })) if act.serial == serial + 1 => match act.state {
                SessionEndState::Asking { waiting: Some(w) } if w.unanswering => break w,
                SessionEndState::Asking { .. } => {}
                state => panic!("the act went {state:?} while the lock screen didn't answer"),
            },
            Some(Ok(_)) => {}
            end => panic!("hit the hang guard waiting for the lock screen's wait to be over ({end:?})"),
        }
    };
    drop(stopped);
    assert!(!waiting.quit, "the notice offers to quit a program app_server started, by app_server's own process: {waiting:?}");
    assert_eq!(waiting.app_id, "olo-lock", "the notice names app_server for the lock screen");
    assert!(server.ipc().request(&Request::EndUnanswering { serial: serial + 1, turn: waiting.turn }).is_err(), "the lock screen's turn could be ended");
    server.ask(Request::CancelEndSession { serial: serial + 1 });
}

/// A restart that every program agreed to, with nobody but an observer
/// following the act (no Deskbar to ask the system): the act ends, and
/// the next one starts afresh. Before, an observer counted as Deskbar,
/// and the act stayed agreed for good, so no Log Out was ever asked
/// again.
#[test]
#[ignore = "live: a headless app_server"]
fn an_act_followed_by_no_deskbar_never_stays_agreed() {
    let server = Server::start();
    let mut acts = Acts::follow(&server);
    server.ask(Request::EndSession { why: SessionEndWhy::Restart, dry_run: true });
    acts.until(1, SessionEndWhy::Restart, SessionEndState::Cancelled { stopped: None });
    server.ask(Request::EndSession { why: SessionEndWhy::LogOut, dry_run: true });
    acts.until(2, SessionEndWhy::LogOut, SessionEndState::Cancelled { stopped: None });
}
