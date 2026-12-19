//! The sign-in window has its own terminal and no saved state. Disposing
//! it drops the connection and the only copy of the reconnect key here.
use crate::{terminal_view::TerminalView, transport::ArmadaConn};
use olo_armada_proto::{CliKind, account_login::{Kind, MAX_BYTES}};
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, IntoElement as _, ParentElement as _, Styled as _, View, WindowOptions,
    div, metrics as m, open_window, px, widgets::{Button, StringView, button_row},
};
use std::{
    io,
    net::Shutdown,
    os::unix::net::UnixStream,
    rc::Rc,
    sync::{Arc, Mutex, mpsc::{self, SyncSender}},
    thread,
};
use zeroize::Zeroizing;

type Bytes = Zeroizing<Vec<u8>>;
type Dial = Arc<dyn Fn() -> io::Result<UnixStream> + Send + Sync>;

// What goes to the daemon: a queue, and the word that ends the sign-in,
// which the writer sends ahead of anything still queued.
struct Sender {
    queue: SyncSender<(Kind, Bytes)>,
    last: Arc<Mutex<Option<Kind>>>,
}

struct Dialog {
    program: CliKind,
    dial: Dial,
    terminal: Child<TerminalView>,
    sender: Option<Sender>,
    phase: Kind,
    key: Option<Bytes>,
    epoch: u64,
    disconnected: bool,
    // The program ended without an account, and the terminal keeps what
    // it printed.
    refused: bool,
}

#[derive(Clone)]
enum Msg {
    Incoming(u64, Kind, Bytes),
    Gone(u64),
    Send(Kind, Bytes),
    // Tells the daemon to discard the sign-in, and closes.
    Discard(Kind),
    Again,
    Dismiss,
}

fn title(program: CliKind) -> String {
    olo_kit::tr!("Add {} Account", program.display_name())
}

fn options(program: CliKind) -> WindowOptions {
    WindowOptions { fixed: true, ..WindowOptions::new(title(program), 660., 120.).dialog().child().fits_content() }
}

// The reconnect key stays here. Providers supplies the current presence
// ticket for the same host and operator on every dial.
pub(super) fn open(program: CliKind, connection: impl Fn() -> Option<(Arc<ArmadaConn>, String)> + Send + Sync + 'static) {
    let dial = Arc::new(move || {
        let (conn, ticket) = connection().ok_or(io::ErrorKind::NotConnected)?;
        conn.open_login(ticket, program).map_err(|_| io::ErrorKind::NotConnected.into())
    });
    open_window(options(program), move |cx| Dialog::new(program, dial, cx));
}

impl Dialog {
    fn new(program: CliKind, dial: Dial, cx: &mut Cx<Self>) -> Self {
        let (typed, resized) = (cx.view_ref(), cx.view_ref());
        let terminal = cx.new_view(move |_| TerminalView::new(
            Some(Rc::new(move |bytes, _, wcx| typed.send(wcx, Msg::Send(Kind::Input, Zeroizing::new(bytes))))),
            Some(Rc::new(move |cols, rows, wcx| {
                let bytes = [cols.to_be_bytes(), rows.to_be_bytes()].concat();
                resized.send(wcx, Msg::Send(Kind::Size, Zeroizing::new(bytes)));
            })),
        ).without_debug_dump());
        let mut dlg = Self { program, dial, terminal, sender: None, phase: Kind::Start, key: None, epoch: 0, disconnected: false, refused: false };
        dlg.connect(cx);
        dlg
    }

    fn connect(&mut self, cx: &mut Cx<Self>) {
        self.disconnect(cx);
        self.phase = Kind::Start;
        self.disconnected = false;
        self.refused = false;
        let (epoch, dial, key, inbox) = (self.epoch, self.dial.clone(), self.key.clone(), cx.messenger());
        let (tx, rx) = mpsc::sync_channel::<(Kind, Bytes)>(16);
        let last = Arc::new(Mutex::new(None));
        self.sender = Some(Sender { queue: tx, last: last.clone() });
        thread::spawn(move || {
            let _ = (|| -> io::Result<()> {
                let mut stream = dial()?;
                if let Some(key) = key {
                    Kind::Attach.send(&mut stream, &key)?;
                } else {
                    Kind::Start.send(&mut stream, &[])?;
                }
                let mut writer = stream.try_clone()?;
                thread::spawn(move || {
                    while let Ok((kind, bytes)) = rx.recv() {
                        // (The last word goes in place of what is still queued.)
                        let word = *last.lock().unwrap();
                        let sent = match word {
                            Some(word) => word.send(&mut writer, &[]),
                            None => kind.send(&mut writer, &bytes),
                        };
                        if sent.is_err() || word.is_some() { break }
                    }
                    let _ = writer.shutdown(Shutdown::Both);
                });
                while let Ok((kind, bytes)) = Kind::read(&mut stream) {
                    inbox.send(Msg::Incoming(epoch, kind, bytes));
                }
                Ok(())
            })();
            inbox.send(Msg::Gone(epoch));
        });
    }

    fn disconnect(&mut self, cx: &mut Cx<Self>) {
        self.sender = None;
        self.epoch += 1;
        self.disconnected = self.key.is_some();
        self.terminal.update(cx, |term, cx| term.empty(cx));
    }

    // Tells the daemon to discard the sign-in, ahead of anything still
    // queued, even with the queue full. (A dialog that lost its connection
    // has nothing to tell. The daemon ends the sign-in's terminal at its
    // deadline, and a save the pool has a receipt for stays for a retry.)
    fn discard(&mut self, kind: Kind) {
        let Some(sender) = self.sender.take() else { return };
        *sender.last.lock().unwrap() = Some(kind);
        // (This wakes a writer waiting on an empty queue. With the queue
        // full the writer is busy, and finds the word before its next.)
        let _ = sender.queue.try_send((kind, Zeroizing::new(Vec::new())));
    }

    fn queue(&mut self, kind: Kind, data: Bytes, cx: &mut Cx<Self>) {
        let Some(Sender { queue: tx, .. }) = &self.sender else { return };
        let sent = if kind == Kind::Input {
            data.chunks(MAX_BYTES).all(|chunk| tx.try_send((kind, Zeroizing::new(chunk.to_vec()))).is_ok())
        } else {
            tx.try_send((kind, data)).is_ok()
        };
        if !sent { self.disconnect(cx); }
    }
}

impl View for Dialog {
    type Message = Msg;

    fn save_state(&mut self, _cx: &mut Cx<Self>) -> Option<String> {
        None
    }

    fn close_requested(&mut self, _cx: &mut Cx<Self>) -> bool {
        self.discard(Kind::Cancel);
        true
    }

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        use Kind::*;
        match message {
            Msg::Incoming(epoch, kind, bytes) if epoch == self.epoch => match kind {
                Key => {
                    self.key = Some(bytes);
                    self.terminal.update(cx, |term, cx| term.load_content(&[], cx));
                    self.terminal.focus(cx);
                }
                Output => self.terminal.update(cx, |term, cx| term.write_vt(&bytes, cx)),
                Exited => {
                    self.phase = Exited;
                    cx.blur();
                }
                // (Before Exited, the daemon won't save what the program did.
                // An older app shows the card instead, as this one does over
                // a terminal with nothing to read.)
                NoAccount if self.phase == Start && self.key.is_some() && self.terminal.read(cx).holds_text() => {
                    self.phase = NoAccount;
                    self.refused = true;
                    self.key = None;
                    self.sender = None;
                    self.epoch += 1;
                    cx.blur();
                }
                Standby | SaveFailed | NoAccount | AlreadyActive | InUse | Added => {
                    self.phase = kind;
                    self.terminal.update(cx, |term, cx| term.empty(cx));
                    if !matches!(kind, Standby | SaveFailed) {
                        self.key = None;
                        self.disconnect(cx);
                    }
                }
                _ => {}
            },
            Msg::Gone(epoch) if epoch == self.epoch => {
                self.disconnect(cx);
                if self.key.is_none() { self.phase = NoAccount; }
            }
            Msg::Send(kind, data) => self.queue(kind, data, cx),
            Msg::Discard(kind) => {
                self.discard(kind);
                cx.close_window();
            }
            Msg::Again => self.connect(cx),
            Msg::Dismiss => cx.close_window(),
            _ => return,
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        use Kind::*;
        let send = |kind| Msg::Send(kind, Zeroizing::new(Vec::new()));
        let cancel = |msg| Button::new("Cancel").on_click(cx.msg(msg));
        // Esc does what Cancel does. While the terminal has the keyboard it
        // takes Esc first, for the program.
        let escape = match self.phase {
            _ if self.refused || self.disconnected => Some(Msg::Dismiss),
            Start | Exited | SaveFailed => Some(Msg::Discard(Cancel)),
            NoAccount => Some(Msg::Dismiss),
            // (The standby question's buttons take Esc themselves.)
            _ => None,
        };
        let mut col = div().w_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET));
        if let Some(msg) = escape {
            let escape = cx.msg::<olo_kit::KeyDownEvent>(msg);
            col = col.on_window_key_down(move |e: &olo_kit::KeyDownEvent, wcx: &mut olo_kit::WindowCx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    wcx.stop_propagation();
                    escape(e, wcx);
                }
            });
        }
        let again = |dismiss, retry| button_row().child(cancel(dismiss))
            .child(Button::new("Try Again").default(true).on_click(cx.msg(retry)));
        if self.refused || !self.disconnected && matches!(self.phase, Start | Exited) {
            let (heading, buttons) = match self.phase {
                _ if self.refused => ("No account added", again(Msg::Dismiss, Msg::Again)),
                Exited => ("Sign-in ended", button_row().child(cancel(Msg::Discard(Cancel)))
                    .child(Button::new("Save Account").default(true).on_click(cx.msg(send(Close))))),
                _ => ("Signing in", button_row().child(cancel(Msg::Discard(Cancel)))),
            };
            col = col.child(StringView::new(heading).bold(true))
                .child(div().h(px(256.)).w_full().child(self.terminal.element()))
                .child(buttons);
        } else {
            let close = || button_row().child(Button::new("Close").default(true).on_click(cx.msg(Msg::Dismiss)));
            let (title, detail, buttons) = if self.disconnected {
                ("The sign-in terminal disconnected.", "Reconnect before the sign-in expires to continue.",
                    button_row().child(cancel(Msg::Dismiss)).child(Button::new("Reconnect").default(true).on_click(cx.msg(Msg::Again))))
            } else {
                match self.phase {
                    SaveFailed => ("Account Pool couldn’t save this sign-in.", "Cancel discards the unsaved sign-in.", again(Msg::Discard(Cancel), send(Retry))),
                    Standby => ("Replace the sign-in for this standby account?", "Account Pool will discard the old sign-in. The account will stay on standby.",
                        crate::keep_or_go(cx, Button::new("Replace").on_click(cx.msg(send(Confirm))), "Cancel", Msg::Discard(Decline))),
                    AlreadyActive => ("This account is already active.", "Account Pool kept the existing sign-in.", close()),
                    InUse => ("A running program is using this account.", "The program keeps its account and continues working.", close()),
                    Added => ("Account added", "Running programs keep their current accounts.", close()),
                    NoAccount => ("No account added", "Try Again opens a new sign-in terminal.", again(Msg::Dismiss, Msg::Again)),
                    _ => unreachable!(),
                }
            };
            let (icon, accent) = if !self.disconnected && matches!(self.phase, AlreadyActive | Added) {
                ("info", crate::theme::palette().keyboard_navigation)
            } else {
                ("warning", olo_kit::widgets::WARNING_AMBER)
            };
            let body = vec![StringView::new(detail).wrap(true).into_element()];
            col = col.child(crate::beos_alert_card("private-login-outcome", icon, accent, title, body, buttons));
        }
        crate::dialog_csd_wrap(&title(self.program), "private-login", col.into_element(), cx)
    }
}

#[test]
fn private_bytes_never_go_with_a_window_on_move_or_reload() {
    use std::{sync::Mutex, time::Duration};
    const HANG_GUARD: Duration = Duration::from_secs(75);
    // TerminalView reads the dump setting once per process.
    #[cfg(debug_assertions)]
    if std::env::var_os("ARMADA_TEST_LOGIN_DUMP").is_none() {
        use tokio::io::AsyncReadExt as _;
        const TEST: &str = "private_login::private_bytes_never_go_with_a_window_on_move_or_reload";
        let home = crate::test_dir::TestDir::new("login");
        let dump = home.join("screen.json");
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", TEST])
            .env_clear().current_dir(&*home)
            .env("HOME", &*home).env("TMPDIR", &*home)
            .env("CODEX_HOME", home.join("codex")).env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("XDG_RUNTIME_DIR", &*home)
            .env("ARMADA_TEST_LOGIN_DUMP", "1").env("OLO_ARMADA_TERM_DUMP", &dump)
            .stdout(std::process::Stdio::piped());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let mut child = command.spawn().unwrap();
            let mut stdout = child.stdout.take().unwrap();
            let mut report = String::new();
            let result = tokio::time::timeout(HANG_GUARD, async {
                stdout.read_to_string(&mut report).await.unwrap();
                child.wait().await.unwrap()
            }).await;
            let Ok(status) = result else {
                let _ = child.kill().await;
                panic!("{TEST} exceeded the 75 s hang guard");
            };
            assert!(status.success() && report.contains("1 passed"), "{TEST} did not pass in the child: {report}");
        });
        assert!(!dump.exists(), "the private terminal wrote a debug dump");
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let (app, mut server) = UnixStream::pair().unwrap();
    server.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let socket = Mutex::new(Some(app));
    let win = open_window(options(CliKind::Codex), move |cx| Dialog::new(CliKind::Codex,
        Arc::new(move || socket.lock().unwrap().take().ok_or(io::ErrorKind::NotConnected.into())), cx));
    assert_eq!(Kind::read(&mut server).unwrap().0, Kind::Start);
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        let epoch = dlg.epoch;
        dlg.message(Msg::Incoming(epoch, Kind::Key, Zeroizing::new(vec![7; 32])), cx);
        dlg.message(Msg::Incoming(epoch, Kind::Output, Zeroizing::new(b"fictional output".to_vec())), cx);
        dlg.message(Msg::Send(Kind::Input, Zeroizing::new(b"fictional input".to_vec())), cx);
        let shown = dlg.terminal.read(cx).copy_text().contains("fictional output");
        let private = dlg.save_state(cx).is_none();
        cx.after_flush(move |_| tx.send((shown, private)).unwrap());
    });
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), (true, true));
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        dlg.message(Msg::Gone(dlg.epoch), cx);
        let cleared = !dlg.terminal.read(cx).copy_text().contains("fictional output");
        let detached = dlg.save_state(cx).is_none();
        tx.send((cleared, detached)).unwrap();
        cx.close_window();
    });
    loop {
        let (kind, bytes) = Kind::read(&mut server).unwrap();
        if kind == Kind::Size { continue }
        assert!(kind == Kind::Input && *bytes == b"fictional input");
        break;
    }
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), (true, true));
}

#[test]
fn return_belongs_to_the_program_until_it_exits_then_saves_the_account() {
    use std::{sync::Mutex, time::Duration};
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let _lint = olo_kit::lint::Lint::new();
    let (app, mut server) = UnixStream::pair().unwrap();
    server.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let socket = Mutex::new(Some(app));
    let win = open_window(options(CliKind::Codex), move |cx| Dialog::new(CliKind::Codex,
        Arc::new(move || socket.lock().unwrap().take().ok_or(io::ErrorKind::NotConnected.into())), cx));
    assert_eq!(Kind::read(&mut server).unwrap().0, Kind::Start);
    let tr = olo_kit::words::tr;
    for (phase, expected, command) in [
        (Kind::Key, vec![tr("Cancel")], Kind::Input),
        (Kind::Exited, vec![tr("Cancel"), tr("Save Account")], Kind::Close),
    ] {
        let (tx, rx) = mpsc::channel();
        win.update(move |dlg, cx| {
            let bytes = if phase == Kind::Key { vec![7; 32] } else { Vec::new() };
            dlg.message(Msg::Incoming(dlg.epoch, phase, Zeroizing::new(bytes)), cx);
            cx.after_flush(move |_| tx.send(()).unwrap());
        });
        rx.recv_timeout(HANG_GUARD).unwrap();
        let buttons: Vec<_> = olo_kit::lint::nodes(&win).into_iter().filter(|n| n.role == "Button").filter_map(|n| n.name).collect();
        assert_eq!(buttons, expected);
        // (The terminal shows the keyboard while the program has it, and
        // gives it up, drawn so at once, when the program ends.)
        assert_eq!(terminal_focused(&win), phase == Kind::Key);
        let (tx, rx) = mpsc::channel();
        win.update(move |_, cx| tx.send(cx.headless_key("enter")).unwrap());
        rx.recv_timeout(HANG_GUARD).unwrap().recv_timeout(HANG_GUARD).unwrap();
        loop {
            let (kind, _) = Kind::read(&mut server).unwrap();
            if kind == Kind::Size { continue }
            assert_eq!(kind, command);
            break;
        }
    }
    win.update(|_, cx| cx.close_window());
}

#[test]
fn a_sign_in_the_daemon_refuses_keeps_what_the_program_printed_and_tries_again() {
    use std::{sync::Mutex, time::Duration};
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let _lint = olo_kit::lint::Lint::new();
    let (first, mut server) = UnixStream::pair().unwrap();
    let (second, mut again) = UnixStream::pair().unwrap();
    for end in [&server, &again] {
        end.set_read_timeout(Some(HANG_GUARD)).unwrap();
    }
    let sockets = Mutex::new(vec![second, first]);
    let win = open_window(options(CliKind::Antigravity), move |cx| Dialog::new(CliKind::Antigravity,
        Arc::new(move || sockets.lock().unwrap().pop().ok_or(io::ErrorKind::NotConnected.into())), cx));
    assert_eq!(Kind::read(&mut server).unwrap().0, Kind::Start);
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        let epoch = dlg.epoch;
        dlg.message(Msg::Incoming(epoch, Kind::Key, Zeroizing::new(vec![7; 32])), cx);
        dlg.message(Msg::Incoming(epoch, Kind::Output, Zeroizing::new(b"Error: fictional refusal\r\n".to_vec())), cx);
        dlg.message(Msg::Incoming(epoch, Kind::NoAccount, Zeroizing::new(Vec::new())), cx);
        let kept = dlg.terminal.read(cx).copy_text().contains("Error: fictional refusal");
        cx.after_flush(move |_| tx.send(kept).unwrap());
    });
    assert!(rx.recv_timeout(HANG_GUARD).unwrap(), "the dialog emptied what the program printed");
    let tr = olo_kit::words::tr;
    let names: Vec<_> = olo_kit::lint::nodes(&win).into_iter().filter_map(|n| n.name).collect();
    assert!(names.iter().any(|n| n == tr("No account added")));
    let buttons: Vec<_> = olo_kit::lint::nodes(&win).into_iter().filter(|n| n.role == "Button").filter_map(|n| n.name).collect();
    assert_eq!(buttons, [tr("Cancel"), tr("Try Again")]);
    assert!(!terminal_focused(&win));
    // (Typing reaches no one, and the refused sign-in's connection is closed.)
    win.update(|dlg, cx| dlg.message(Msg::Send(Kind::Input, Zeroizing::new(b"q\r".to_vec())), cx));
    loop {
        match Kind::read(&mut server) {
            Ok((Kind::Size, _)) => continue,
            Ok((kind, _)) => panic!("the refused sign-in was sent {kind:?}"),
            Err(e) => { assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof); break }
        }
    }
    let (tx, rx) = mpsc::channel();
    win.update(move |_, cx| tx.send(cx.headless_key("enter")).unwrap());
    rx.recv_timeout(HANG_GUARD).unwrap().recv_timeout(HANG_GUARD).unwrap();
    assert_eq!(Kind::read(&mut again).unwrap().0, Kind::Start);
    let buttons: Vec<_> = olo_kit::lint::nodes(&win).into_iter().filter(|n| n.role == "Button").filter_map(|n| n.name).collect();
    assert_eq!(buttons, [tr("Cancel")]);
    win.update(|_, cx| cx.close_window());
}

// Whether the terminal, as an agent reads it, has the keyboard.
#[cfg(test)]
fn terminal_focused(win: &olo_kit::WindowHandle<Dialog>) -> bool {
    olo_kit::lint::nodes(win).into_iter().find(|n| n.role == "Terminal").expect("the terminal").focused
}

#[test]
fn cancel_discards_the_sign_in_and_closes_in_one_press() {
    use std::{sync::Mutex, time::Duration};
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let _lint = olo_kit::lint::Lint::new();
    let tr = olo_kit::words::tr;
    // (Each state as the daemon brings it: the replies after the key.)
    let states: [(&[Kind], Kind); 4] = [
        (&[], Kind::Cancel),
        (&[Kind::Exited], Kind::Cancel),
        (&[Kind::Exited, Kind::SaveFailed], Kind::Cancel),
        (&[Kind::Exited, Kind::Standby], Kind::Decline),
    ];
    for (replies, discard) in states {
        let (app, mut server) = UnixStream::pair().unwrap();
        server.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let socket = Mutex::new(Some(app));
        let win = open_window(options(CliKind::Claude), move |cx| Dialog::new(CliKind::Claude,
            Arc::new(move || socket.lock().unwrap().take().ok_or(io::ErrorKind::NotConnected.into())), cx));
        assert_eq!(Kind::read(&mut server).unwrap().0, Kind::Start);
        let (tx, rx) = mpsc::channel();
        win.update(move |dlg, cx| {
            dlg.message(Msg::Incoming(dlg.epoch, Kind::Key, Zeroizing::new(vec![7; 32])), cx);
            dlg.message(Msg::Incoming(dlg.epoch, Kind::Output, Zeroizing::new(b"https://sign-in.invalid/fictional".to_vec())), cx);
            for &kind in replies {
                dlg.message(Msg::Incoming(dlg.epoch, kind, Zeroizing::new(Vec::new())), cx);
            }
            cx.after_flush(move |_| tx.send(()).unwrap());
        });
        rx.recv_timeout(HANG_GUARD).unwrap();
        let cancel = olo_kit::lint::nodes(&win).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr("Cancel"))).expect("a Cancel button");
        let at = olo_kit::point(olo_kit::px(cancel.x + cancel.width / 2.), olo_kit::px(cancel.y + cancel.height / 2.));
        win.update(move |_, cx| cx.headless_click(at));
        loop {
            let (kind, _) = Kind::read(&mut server).unwrap();
            if kind == Kind::Size { continue }
            assert_eq!(kind, discard, "after {replies:?}");
            break;
        }
        // (A window that has closed runs nothing more, and drops what it was given.)
        let (tx, rx) = mpsc::channel();
        win.update(move |_, _| tx.send(()).unwrap());
        assert_eq!(rx.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Disconnected), "the window stayed open after {replies:?}");
    }
}

#[test]
fn cancel_reaches_the_daemon_ahead_of_a_full_queue() {
    use std::{io::Read, os::fd::AsRawFd, time::Duration};
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let _lint = olo_kit::lint::Lint::new();
    let (app, mut server) = UnixStream::pair().unwrap();
    server.set_read_timeout(Some(HANG_GUARD)).unwrap();
    // (The app's end holds little unread, so its writer waits inside a
    // message until the daemon reads.)
    let small: libc::c_int = 1;
    // SAFETY: setsockopt reads one int of the size given, from a live local.
    let set = unsafe { libc::setsockopt(app.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, (&raw const small).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
    assert_eq!(set, 0);
    let socket = Mutex::new(Some(app));
    let win = open_window(options(CliKind::Claude), move |cx| Dialog::new(CliKind::Claude,
        Arc::new(move || socket.lock().unwrap().take().ok_or(io::ErrorKind::NotConnected.into())), cx));
    assert_eq!(Kind::read(&mut server).unwrap().0, Kind::Start);
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        dlg.message(Msg::Incoming(dlg.epoch, Kind::Key, Zeroizing::new(vec![7; 32])), cx);
        dlg.message(Msg::Send(Kind::Input, Zeroizing::new(vec![b'a'; MAX_BYTES])), cx);
        cx.after_flush(move |_| tx.send(()).unwrap());
    });
    rx.recv_timeout(HANG_GUARD).unwrap();
    // The writer has begun the long message: its head is here, its bytes
    // wait. (Sizes the terminal sent before it are read whole.)
    let mut head = [0; 3];
    let long = loop {
        server.read_exact(&mut head).unwrap();
        let len = usize::from(u16::from_be_bytes([head[1], head[2]]));
        if head[0] == Kind::Size as u8 {
            server.read_exact(&mut [0; 4][..len]).unwrap();
            continue;
        }
        assert_eq!(head[0], Kind::Input as u8);
        break len;
    };
    // Typing fills the queue behind it, then Cancel (what its button sends).
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        let queue = &dlg.sender.as_ref().expect("connected").queue;
        while queue.try_send((Kind::Input, Zeroizing::new(b"q".to_vec()))).is_ok() {}
        dlg.message(Msg::Discard(Kind::Cancel), cx);
        tx.send(()).unwrap();
    });
    rx.recv_timeout(HANG_GUARD).unwrap();
    server.read_exact(&mut vec![0; long]).unwrap();
    let mut after = Vec::new();
    loop {
        match Kind::read(&mut server) {
            Ok((kind, _)) => after.push(kind),
            Err(e) => { assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof); break }
        }
    }
    assert_eq!(after, [Kind::Cancel], "what the daemon heard after the long message");
    let (tx, rx) = mpsc::channel();
    win.update(move |_, _| tx.send(()).unwrap());
    assert_eq!(rx.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Disconnected), "the window stayed open");
}

#[test]
fn escape_is_the_programs_while_it_has_the_keyboard_then_cancels() {
    use std::{sync::Mutex, time::Duration};
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let _lint = olo_kit::lint::Lint::new();
    let (app, mut server) = UnixStream::pair().unwrap();
    server.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let socket = Mutex::new(Some(app));
    let win = open_window(options(CliKind::Claude), move |cx| Dialog::new(CliKind::Claude,
        Arc::new(move || socket.lock().unwrap().take().ok_or(io::ErrorKind::NotConnected.into())), cx));
    assert_eq!(Kind::read(&mut server).unwrap().0, Kind::Start);
    let press = |key: &'static str| {
        let (tx, rx) = mpsc::channel();
        win.update(move |_, cx| tx.send(cx.headless_key(key)).unwrap());
        rx.recv_timeout(HANG_GUARD).unwrap().recv_timeout(HANG_GUARD).unwrap();
    };
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        dlg.message(Msg::Incoming(dlg.epoch, Kind::Key, Zeroizing::new(vec![7; 32])), cx);
        cx.after_flush(move |_| tx.send(()).unwrap());
    });
    rx.recv_timeout(HANG_GUARD).unwrap();
    press("escape");
    loop {
        let (kind, bytes) = Kind::read(&mut server).unwrap();
        if kind == Kind::Size { continue }
        assert!(kind == Kind::Input && *bytes == b"\x1b", "Esc sent {kind:?}");
        break;
    }
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        dlg.message(Msg::Incoming(dlg.epoch, Kind::Exited, Zeroizing::new(Vec::new())), cx);
        cx.after_flush(move |_| tx.send(()).unwrap());
    });
    rx.recv_timeout(HANG_GUARD).unwrap();
    press("escape");
    loop {
        let (kind, _) = Kind::read(&mut server).unwrap();
        if kind == Kind::Size { continue }
        assert_eq!(kind, Kind::Cancel);
        break;
    }
    let (tx, rx) = mpsc::channel();
    win.update(move |_, _| tx.send(()).unwrap());
    assert_eq!(rx.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Disconnected), "Esc left the ended sign-in open");
}

#[test]
fn a_sign_in_that_ends_with_nothing_printed_shows_the_card() {
    use std::{sync::Mutex, time::Duration};
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let _lint = olo_kit::lint::Lint::new();
    let (app, mut server) = UnixStream::pair().unwrap();
    server.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let socket = Mutex::new(Some(app));
    let win = open_window(options(CliKind::Antigravity), move |cx| Dialog::new(CliKind::Antigravity,
        Arc::new(move || socket.lock().unwrap().take().ok_or(io::ErrorKind::NotConnected.into())), cx));
    assert_eq!(Kind::read(&mut server).unwrap().0, Kind::Start);
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        dlg.message(Msg::Incoming(dlg.epoch, Kind::Key, Zeroizing::new(vec![7; 32])), cx);
        // (Only line ends and spaces: nothing to read.)
        dlg.message(Msg::Incoming(dlg.epoch, Kind::Output, Zeroizing::new(b"\r\n   \r\n".to_vec())), cx);
        dlg.message(Msg::Incoming(dlg.epoch, Kind::NoAccount, Zeroizing::new(Vec::new())), cx);
        cx.after_flush(move |_| tx.send(()).unwrap());
    });
    rx.recv_timeout(HANG_GUARD).unwrap();
    let tr = olo_kit::words::tr;
    let nodes = olo_kit::lint::nodes(&win);
    assert!(nodes.iter().all(|n| n.role != "Terminal"), "an empty terminal stayed");
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some(tr("No account added"))));
    win.update(|_, cx| cx.close_window());
}
