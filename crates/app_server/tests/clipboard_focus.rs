//! Whose copies the clipboard takes, on a headless app_server with two real
//! programs (this test's binary run again): the one with the keyboard, or
//! whose menu had it and has just closed, wherever the pointer is. A program
//! whose copy isn't taken is told so, and what was there stays.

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
    io::{BufRead as _, BufReader, Write as _},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::Instant,
};

use olo_interface::{
    ClipboardItem, Corner, Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, MouseMoveEvent, Styled as _, View, WindowKind, WindowSpec, clipboard, div, point, px,
    size,
};
use olo_protocol::{EventKind, Frame, Reply, Request, SyntheticEvent, WindowId};

/// Which program this binary runs as, when it runs as one.
const PROGRAM: &str = "OLO_CLIPBOARD_FOCUS_PROGRAM";
/// What a program says, on its standard output (after what its test harness
/// writes there).
const SAYS: &str = "clipboard: ";
const M: u32 = 50;
const RETURN: u32 = 28;
const LEFT: u32 = 0x110;

/// Copies `text`, and says whether it was taken.
fn copy(text: &str) {
    let said = text.to_owned();
    clipboard::write_then(ClipboardItem::new_string(text.into()), move |taken| println!("\n{SAYS}{said} {}", if taken { "taken" } else { "refused" }));
}

/// A program's window: M opens its menu, whose Return copies.
struct Window(FocusHandle);

impl View for Window {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div()
            .size_full()
            .track_focus(&self.0)
            .on_mouse_move(|_: &MouseMoveEvent, _| println!("\n{SAYS}the pointer"))
            .on_key_down(|e: &KeyDownEvent, cx| {
                if e.keystroke.key == "m" {
                    let anchor = olo_interface::Bounds::new(point(px(10.0), px(10.0)), size(px(1.0), px(1.0)));
                    let kind = WindowKind::Popup { parent: cx.window_id(), anchor, corner: Corner::TopLeft, offset: point(px(0.0), px(0.0)) };
                    cx.open_window_here(WindowSpec { kind, ..WindowSpec::new("Menu", 80.0, 40.0) }, |cx| {
                        let focus = FocusHandle::new();
                        focus.focus(cx);
                        Menu(focus)
                    });
                }
            })
            .into_element()
    }

    fn window_activated(&mut self, active: bool, _: &mut Cx<Self>) {
        if active {
            println!("\n{SAYS}the keyboard");
        }
    }
}

struct Menu(FocusHandle);

impl View for Menu {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div()
            .size_full()
            .track_focus(&self.0)
            .on_key_down(|e: &KeyDownEvent, cx| {
                if e.keystroke.key == "enter" {
                    cx.close_window();
                    copy("menu");
                }
            })
            .into_element()
    }

    fn window_activated(&mut self, active: bool, _: &mut Cx<Self>) {
        if active {
            println!("\n{SAYS}the menu");
        }
    }
}

fn program(name: &str) {
    olo_interface::quit_limit_for_tests(headless::HANG_GUARD);
    let title = name.to_owned();
    olo_interface::run(&format!("olo.test.clipboard-{name}"), move |app| {
        app.open_window(WindowSpec { no_parent: true, ..WindowSpec::new(title, 240.0, 160.0) }, |cx| {
            let focus = FocusHandle::new();
            focus.focus(cx);
            Window(focus)
        });
        std::thread::spawn(|| {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                let text = |item: Option<&ClipboardItem>| item.and_then(|i| i.text()).unwrap_or_default();
                let paste = move || clipboard::paste_item(move |item| println!("\n{SAYS}pasted {}", text(item.as_ref())));
                match line.split_once(' ').unwrap_or((&line, "")) {
                    ("quit", _) => olo_interface::quit(),
                    ("paste", _) => paste(),
                    // Copied, and read again before the display can answer.
                    ("copy-and-read", copied) => {
                        copy(copied);
                        paste();
                        clipboard::replace_own(move |own| {
                            println!("\n{SAYS}to replace {}", text(Some(own)));
                            None
                        });
                    }
                    // Copied, read, and copied again, all asked of app_server
                    // by when this says so.
                    ("in-a-row", _) => {
                        copy("first");
                        paste();
                        copy("second");
                        _ = olo_interface::take_frame_stats();
                        println!("\n{SAYS}asked");
                    }
                    _ => copy(&line),
                }
            }
        });
    });
}

/// One of the programs, as the test drives it.
struct Program {
    child: Child,
    stdin: ChildStdin,
    said: mpsc::Receiver<String>,
    window: WindowId,
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Program {
    /// Program `name`, its window open at `x`.
    fn start(server: &Server, test: &str, name: &str, x: i32) -> Self {
        let dir = server.dir.path();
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
            .stderr(std::fs::File::create(dir.join(format!("{name}.stderr"))).unwrap())
            .spawn()
            .expect("start a program");
        let stdin = child.stdin.take().unwrap();
        let (tell, said) = mpsc::channel();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        std::thread::spawn(move || lines.map_while(Result::ok).filter_map(|line| line.strip_prefix(SAYS).map(str::to_owned)).try_for_each(|line| tell.send(line)));
        let mut events = server.ipc().into_events_of(&[EventKind::Windows, EventKind::Painted]).unwrap();
        let window = loop {
            let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no window list") };
            if let Some(w) = windows.iter().find(|w| w.title == name && w.focused && !w.settling) {
                break w.id;
            }
            assert!(matches!(events.next(), Some(Ok(_))), "hit the hang guard waiting for {name}'s window");
        };
        server.ask(Request::Place { id: window, frame: Frame { x, y: 200, width: 240, height: 160 } });
        let mut program = Program { child, stdin, said, window };
        program.until(server, "the keyboard");
        program
    }

    /// Waits until the program says `what`.
    fn until(&mut self, server: &Server, what: &str) {
        self.until_one(server, &[what]);
    }

    /// Waits until the program says one of `what`, and gives it.
    fn until_one(&mut self, server: &Server, what: &[&str]) -> String {
        loop {
            let left = server.deadline.saturating_duration_since(Instant::now());
            let said = self.said.recv_timeout(left).unwrap_or_else(|e| panic!("hit the hang guard waiting for a program to say one of {what:?}: {e}"));
            if what.contains(&said.as_str()) {
                return said;
            }
        }
    }

    /// Copies `text`: whether the program was told it was taken.
    fn copies(&mut self, server: &Server, text: &str) -> bool {
        self.tell(text);
        self.until_one(server, &[&format!("{text} taken"), &format!("{text} refused")]).ends_with("taken")
    }

    fn tell(&mut self, what: &str) {
        writeln!(self.stdin, "{what}").unwrap();
    }

    /// Moves the pointer into its window, and waits until it knows.
    fn point(&mut self, server: &Server) {
        let at = |x| SyntheticEvent::MoveOn { window: self.window, x, y: 120.0 };
        server.ask(Request::Synthetic { events: vec![at(150.0), at(160.0)] });
        self.said.try_iter().for_each(drop);
        server.ask(Request::Synthetic { events: vec![at(170.0), at(180.0)] });
        self.until(server, "the pointer");
    }
}

fn press(server: &Server, key: u32) {
    server.ask(Request::Synthetic { events: [true, false].map(|pressed| SyntheticEvent::Key { key, pressed }).into() });
}

/// (Faults: a program with the pointer in its window and the keyboard in
/// another's was told a copy app_server had refused was on the clipboard, and
/// ran on after its Quit to hold it. One whose menu had just closed under the
/// keyboard, with the pointer elsewhere, didn't copy at all.)
#[test]
#[ignore = "live: two programs on a headless app_server"]
fn a_program_is_told_whether_the_clipboard_took_its_copy() {
    const TEST: &str = "a_program_is_told_whether_the_clipboard_took_its_copy";
    if let Ok(name) = std::env::var(PROGRAM) {
        return program(&name);
    }
    let server = Server::start();
    let mut one = Program::start(&server, TEST, "one", 100);
    let mut other = Program::start(&server, TEST, "other", 700);
    assert!(other.copies(&server, "others"), "a copy of the program with the keyboard isn't taken");
    one.point(&server);
    assert!(!one.copies(&server, "pointed"), "said to be on the clipboard, with the keyboard in another program");
    other.tell("paste");
    other.until(&server, "pasted others");
    other.tell("copy-and-read others again");
    assert_eq!(other.until_one(&server, &["pasted others", "pasted others again"]), "pasted others again", "Paste right after Copy gave what was copied before it");
    assert_eq!(other.until_one(&server, &["to replace others", "to replace others again"]), "to replace others again", "a copy was to be replaced that a later one had taken the place of");

    // Its menu opened and chosen from by keys, with the pointer elsewhere.
    server.ask(Request::Synthetic { events: [true, false].map(|pressed| SyntheticEvent::Button { button: LEFT, pressed }).into() });
    one.until(&server, "the keyboard");
    press(&server, M);
    one.until(&server, "the menu");
    server.ask(Request::Synthetic { events: vec![SyntheticEvent::MoveOn { window: other.window, x: 150.0, y: 120.0 }] });
    press(&server, RETURN);
    assert_eq!(one.until_one(&server, &["menu taken", "menu refused"]), "menu taken");

    // Another copies, and this one is refused again: Quit has nothing to
    // stay for.
    server.ask(Request::Activate { id: other.window });
    other.until(&server, "the keyboard");
    assert!(other.copies(&server, "later"));
    one.point(&server);
    assert!(!one.copies(&server, "pointed"));
    one.tell("quit");
    let (tell, ended) = mpsc::channel();
    let pid = one.child.id();
    std::thread::spawn(move || {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: waits for a child of this test's, which its `Program` reaps.
        let _ = tell.send(unsafe { libc::waitid(libc::P_PID, pid, info.as_mut_ptr(), libc::WEXITED | libc::WNOWAIT) });
    });
    let left = server.deadline.saturating_duration_since(Instant::now());
    assert_eq!(ended.recv_timeout(left).expect("the program runs on after its Quit, for a copy that was refused"), 0);
    other.tell("paste");
    other.until(&server, "pasted later");

    // Both answers of a Copy, Paste, Copy come together: what is pasted is
    // the copy before it.
    let held = |other: &mut Program| {
        // SAFETY: stops this test's app_server, which `Server` reaps, and
        // waits until it has.
        let stopped = unsafe { libc::kill(server.pid as i32, libc::SIGSTOP) == 0 && libc::waitid(libc::P_PID, server.pid, &mut std::mem::zeroed(), libc::WSTOPPED | libc::WNOWAIT) == 0 };
        assert!(stopped, "app_server couldn't be held still");
        other.tell("in-a-row");
        other.until(&server, "asked");
    };
    let goes_on = |signal| {
        // SAFETY: a signal to this test's app_server, which `Server` reaps.
        assert_eq!(unsafe { libc::kill(server.pid as i32, signal) }, 0);
    };
    held(&mut other);
    goes_on(libc::SIGCONT);
    assert_eq!(other.until_one(&server, &["pasted first", "pasted second"]), "pasted first", "Paste gave what was copied after it");
    other.until(&server, "second taken");
    // app_server gone instead: neither is taken, and Paste still gives what
    // is there.
    held(&mut other);
    goes_on(libc::SIGKILL);
    let answers = [(); 3].map(|()| other.said.recv_timeout(server.deadline.saturating_duration_since(Instant::now())).unwrap_or_else(|_| "no answer".into()));
    assert_eq!(answers, ["first refused", "second refused", "pasted second"]);
}
