//! The sign-in window has its own terminal and no saved state. Closing
//! it cancels the sign-in before the app gives up the reconnect key.
use crate::{terminal_view::TerminalView, transport::ArmadaConn};
use olo_armada_proto::{
    CliKind,
    account_login::{self as wire, Kind, MAX_BYTES},
};
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, IntoElement as _, ParentElement as _, SharedString, Styled as _, View, WindowOptions, div, metrics as m, open_window, px,
    widgets::{Button, StringView, button_row},
};
use olo_rex_term::settings::TermLook;
use std::{
    io,
    net::Shutdown,
    os::unix::net::UnixStream,
    rc::Rc,
    sync::{Arc, Mutex, Weak, mpsc},
    thread,
};
use zeroize::Zeroizing;

type Bytes = Zeroizing<Vec<u8>>;
type Dial = Arc<dyn Fn() -> io::Result<UnixStream> + Send + Sync>;

fn terminal_size(cols: u16, rows: u16) -> Bytes {
    Zeroizing::new([cols.to_be_bytes(), rows.to_be_bytes()].concat())
}

// What goes to the daemon: a queue, and the word that ends the sign-in,
// which the writer sends ahead of anything still queued.
struct Sender {
    queue: wire::WriteQueue,
    last: Arc<Mutex<Option<Kind>>>,
}

impl Sender {
    fn discard(&self, kind: Kind) {
        let mut last = self.last.lock().unwrap();
        if last.is_some() {
            return;
        }
        *last = Some(kind);
        // Wake an idle writer. A busy one sees the request before its next write.
        self.queue.push(kind, Zeroizing::new(Vec::new()));
    }
}

// The window owns the connection. A lost connection drops the sender
// and leaves the window free to reconnect with its key.
struct Writing {
    sender: Weak<Sender>,
    ended: mpsc::Receiver<()>,
}

static WRITERS: Mutex<Vec<Writing>> = Mutex::new(Vec::new());

/// On the way out, or just before exec, cancel every connected sign-in.
/// All writers share one deadline, even if a host stops reading.
pub(super) fn finish() {
    finish_within(std::time::Duration::from_secs(1));
}

fn finish_within(limit: std::time::Duration) -> bool {
    let writers = std::mem::take(&mut *WRITERS.lock().unwrap());
    let deadline = std::time::Instant::now() + limit;
    for writer in &writers {
        if let Some(sender) = writer.sender.upgrade() {
            sender.discard(Kind::Cancel);
        }
    }
    writers.into_iter().all(|w| {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        !matches!(w.ended.recv_timeout(left), Err(mpsc::RecvTimeoutError::Timeout))
    })
}

struct Dialog {
    program: CliKind,
    dial: Dial,
    ended: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    terminal: Child<TerminalView>,
    sender: Option<Arc<Sender>>,
    phase: Kind,
    key: Option<Bytes>,
    epoch: u64,
    disconnected: bool,
    // The program ended without an account, and the terminal keeps what
    // it printed.
    refused: bool,
    reason: Reason,
}

// Why no account was added, as far as this app can tell. The app and the
// host's daemon can be from different releases.
#[derive(Clone, Copy)]
enum Reason {
    Told(wire::Failure),
    // An older host gives no reason.
    Untold,
    // A newer host can give one that this app has no words for.
    Unknown,
    // The connection ended before the host opened a terminal.
    Unopened,
}

impl Reason {
    fn read(bytes: &[u8]) -> Self {
        match wire::Failure::read(bytes) {
            Some(why) => Self::Told(why),
            None if bytes.is_empty() => Self::Untold,
            None => Self::Unknown,
        }
    }

    // What happened, and what the person can do about it.
    fn words(self, program: CliKind) -> (SharedString, SharedString) {
        use olo_kit::tr;
        use wire::Failure::*;
        let name = program.display_name();
        let again = || tr!("Try Again opens a new sign-in terminal.").into();
        match self {
            Self::Told(TimedOut) => (tr!("Sign-in timed out after 10 minutes.").into(), again()),
            Self::Told(Stopped) => (tr!("The scheduler stopped sign-in.").into(), again()),
            Self::Told(CouldNotStart) => (tr!("The sign-in program couldn’t start.").into(), tr!("Check that {} is installed on the host, then try again.", name).into()),
            Self::Told(NotReady) => (tr!("Account Pool isn’t ready on the host.").into(), tr!("Check that Token Manager is running there and the disk has free space, then try again.").into()),
            Self::Told(Busy) => (tr!("Another change to {} accounts is in progress.", name).into(), tr!("Wait for it to finish, then try again.").into()),
            Self::Told(Unfinished) => (tr!("{} didn’t finish signing in.", name).into(), again()),
            Self::Told(NoSignIn) => (tr!("Account Pool found no {} sign-in to save.", name).into(), tr!("Try again. If {} says it signed in, update Olo on the host.", name).into()),
            Self::Told(Unreadable) => (tr!("Account Pool can’t read this {} sign-in.", name).into(), tr!("Update Olo and {} on the host, then try again.", name).into()),
            Self::Told(Unnamed) => (tr!("{} didn’t say which account signed in.", name).into(), again()),
            Self::Told(Mixed) => (tr!("This sign-in names two different accounts or organizations.").into(), again()),
            Self::Told(OtherKind) => (
                tr!("Account Pool doesn’t take this kind of {} account.", name).into(),
                if program == CliKind::Antigravity { tr!("Try again with a personal Google account.").into() } else { tr!("Try again with a subscription account, not an API key.").into() },
            ),
            Self::Told(InTokenManager) => (tr!("Token Manager already has this sign-in.").into(), tr!("Remove it from Token Manager, then try again.").into()),
            Self::Told(Changed) => (tr!("The host’s {} accounts changed during sign-in.", name).into(), tr!("Check them in Providers, then try again.").into()),
            Self::Told(NoAnswer) => (tr!("Account Pool stopped answering.").into(), tr!("It may have saved the account. Check Providers before you try again.").into()),
            Self::Untold => (tr!("No account added").into(), tr!("The host didn’t say why. Update Olo on the host, then try again.").into()),
            Self::Unknown => (tr!("No account added").into(), tr!("Update Olo on this computer to see the host’s reason, then try again.").into()),
            Self::Unopened => (tr!("The sign-in terminal couldn’t open.").into(), tr!("Check that the host is connected and has no other {} sign-in open, then try again.", name).into()),
        }
    }
}

#[derive(Clone)]
enum Msg {
    Incoming(u64, Kind, Bytes),
    Gone(u64),
    Ended(u64),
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

pub(super) struct LoginWindow {
    host: crate::config::HostEntry,
    user: olo_armada_proto::UserIdentity,
    program: CliKind,
    window: olo_kit::WindowHandle<Dialog>,
}

// The reconnect key stays here. Providers supplies the current presence
// ticket for the same host and operator on every dial.
pub(super) fn open(
    windows: &mut Vec<LoginWindow>,
    program: CliKind,
    look: TermLook,
    host: crate::config::HostEntry,
    user: olo_armada_proto::UserIdentity,
    connection: impl Fn(&crate::config::HostEntry, &olo_armada_proto::UserIdentity) -> Option<(Arc<ArmadaConn>, String, Option<u8>)> + Send + Sync + 'static,
) {
    windows.retain(|w| w.window.is_open());
    let existing = windows.iter().find(|w| w.program == program && w.host == host && w.user == user);
    if olo_kit::raise(existing.map(|w| &w.window)) {
        return;
    }
    let (original, owner) = (host.clone(), user.clone());
    let current = Arc::new(move || connection(&original, &owner));
    let open_stream = current.clone();
    let dial = Arc::new(move || {
        let (conn, ticket, version) = open_stream().ok_or(io::ErrorKind::NotConnected)?;
        conn.open_login(ticket, program, version).map_err(|_| io::ErrorKind::NotConnected.into())
    });
    let window = open_window(options(program), move |cx| {
        let mut dialog = Dialog::new(program, dial, cx);
        dialog.ended = Some(Arc::new(move || current().is_some_and(|(conn, ..)| crate::provider_accounts::sign_in_ended(conn, program))));
        dialog.terminal.update(cx, |view, cx| view.set_look(look, cx));
        dialog
    });
    windows.push(LoginWindow { host, user, program, window });
}

impl Drop for Dialog {
    fn drop(&mut self) {
        self.discard(Kind::Cancel);
    }
}

impl Dialog {
    fn new(program: CliKind, dial: Dial, cx: &mut Cx<Self>) -> Self {
        let (typed, resized) = (cx.view_ref(), cx.view_ref());
        let terminal = cx.new_view(move |_| {
            TerminalView::new(
                Some(Rc::new(move |bytes, _, wcx| typed.send(wcx, Msg::Send(Kind::Input, Zeroizing::new(bytes))))),
                Some(Rc::new(move |cols, rows, wcx| resized.send(wcx, Msg::Send(Kind::Size, terminal_size(cols, rows))))),
            )
            .without_debug_dump()
        });
        let mut dlg = Self { program, dial, ended: None, terminal, sender: None, phase: Kind::Start, key: None, epoch: 0, disconnected: false, refused: false, reason: Reason::Untold };
        dlg.connect(cx);
        dlg
    }

    fn connect(&mut self, cx: &mut Cx<Self>) {
        self.disconnect(cx);
        self.phase = Kind::Start;
        self.disconnected = false;
        self.refused = false;
        self.reason = Reason::Untold;
        let (epoch, dial, key, inbox) = (self.epoch, self.dial.clone(), self.key.clone(), cx.messenger());
        let check_ended = self.ended.clone();
        let (tx, rx) = wire::write_queue();
        let last = Arc::new(Mutex::new(None));
        let sender = Arc::new(Sender { queue: tx, last: last.clone() });
        let (done, ended) = mpsc::channel();
        {
            let mut writers = WRITERS.lock().unwrap();
            writers.retain(|w| matches!(w.ended.try_recv(), Err(mpsc::TryRecvError::Empty)));
            writers.push(Writing { sender: Arc::downgrade(&sender), ended });
        }
        self.sender = Some(sender);
        thread::spawn(move || {
            let mut unanswered = key.is_some();
            let _ = (|| -> io::Result<()> {
                let mut stream = dial()?;
                if let Some(key) = key {
                    Kind::Attach.send(&mut stream, &key)?;
                } else if last.lock().unwrap().is_some() {
                    return Ok(());
                } else {
                    Kind::Start.send(&mut stream, &[])?;
                }
                let mut writer = stream.try_clone()?;
                thread::spawn(move || {
                    // Dropping this wakes finish, including on a failed dial or write.
                    let _done = done;
                    for (kind, bytes) in rx {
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
                    unanswered = false;
                    inbox.send(Msg::Incoming(epoch, kind, bytes));
                }
                Ok(())
            })();
            // A lost stream and an expired sign-in can both end without
            // an answer to Attach. Keep the key unless the same host
            // now offers Add Account for this program.
            if unanswered && check_ended.is_some_and(|check| check()) {
                inbox.send(Msg::Ended(epoch));
            } else {
                inbox.send(Msg::Gone(epoch));
            }
        });
    }

    fn disconnect(&mut self, cx: &mut Cx<Self>) {
        self.sender = None;
        self.epoch += 1;
        self.disconnected = self.key.is_some();
        self.terminal.update(cx, |term, cx| {
            term.set_reads_only(false, cx);
            term.empty(cx);
        });
    }

    // Tells the daemon to discard the sign-in, ahead of anything still
    // queued, even with the queue full. (A dialog that lost its connection
    // has nothing to tell. The daemon ends the sign-in's terminal at its
    // deadline, and a save the pool has a receipt for stays for a retry.)
    fn discard(&mut self, kind: Kind) {
        if let Some(sender) = self.sender.take() {
            sender.discard(kind);
        }
    }

    // Whether the dialog shows the terminal, not a card.
    fn shows_terminal(&self) -> bool {
        self.refused || !self.disconnected && (self.phase == Kind::Start || self.phase == Kind::Exited && self.key.is_some())
    }

    // The Edit menu for the terminal's text, with the main window's items
    // and keys.
    fn edit_menu(&self, cx: &Cx<Self>) -> olo_kit::Menu {
        let on = |command| self.edit_on(command, cx);
        olo_kit::Menu::new("Edit")
            .item("Copy", "terminal.copy").key("c").enabled(on("terminal.copy"))
            .item("Paste", "terminal.paste").key("v").enabled(on("terminal.paste"))
            .separator()
            .item("Select All", "terminal.select_all").key("a").enabled(on("terminal.select_all"))
    }

    // Whether the Edit menu's `command` is on, for its item and for an
    // agent that runs it. Copy needs a selection, and Paste follows the
    // terminal's right-click menu. Over a card, every item is off.
    fn edit_on(&self, command: &str, cx: &Cx<Self>) -> bool {
        if !self.shows_terminal() {
            return false;
        }
        let terminal = self.terminal.read(cx);
        match command {
            "terminal.copy" => terminal.has_selection(),
            "terminal.paste" => terminal.paste_enabled(),
            "terminal.select_all" => true,
            _ => false,
        }
    }

    fn queue(&mut self, kind: Kind, data: Bytes, cx: &mut Cx<Self>) {
        let Some(Sender { queue: tx, .. }) = self.sender.as_deref() else { return };
        let sent = if kind == Kind::Input { data.chunks(MAX_BYTES).all(|chunk| tx.push(kind, Zeroizing::new(chunk.to_vec()))) } else { tx.push(kind, data) };
        if !sent {
            self.disconnect(cx);
        }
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

    // Runs the Edit menu's commands on the terminal, whether or not it has
    // the keyboard. A command whose item is off does nothing and answers
    // false, before Paste asks the clipboard for anything.
    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if !self.edit_on(command, cx) {
            return false;
        }
        match command {
            "terminal.copy" => self.terminal.update(cx, |t, cx| t.copy(cx)),
            "terminal.paste" => self.terminal.update(cx, |t, cx| t.paste(cx)),
            _ => self.terminal.update(cx, |t, cx| t.select_all(cx)),
        }
        true
    }

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        use Kind::*;
        let page = |d: &Dialog| (!d.shows_terminal()).then_some((d.phase, d.disconnected));
        let before = page(self);
        match message {
            Msg::Incoming(epoch, kind, bytes) if epoch == self.epoch => match kind {
                Key => {
                    self.key = Some(bytes);
                    // The blank terminal keeps its size to itself. If the window
                    // already drew, the first resize happened before the key arrived.
                    let grid = self.terminal.update(cx, |term, cx| {
                        term.load_content(&[], cx);
                        term.grid()
                    });
                    if let Some((cols, rows)) = grid {
                        self.queue(Size, terminal_size(cols, rows), cx);
                    }
                    self.terminal.focus(cx);
                }
                Output => self.terminal.update(cx, |term, cx| term.write_vt(&bytes, cx)),
                // (Once the program has ended, the terminal reads only, so a
                // click in it leaves Esc and Return to the dialog.)
                Exited => {
                    self.phase = Exited;
                    self.terminal.update(cx, |term, cx| term.set_reads_only(true, cx));
                    cx.blur();
                }
                // (Before Exited, the daemon won't save what the program did.
                // An older app shows the card instead, as this one does over
                // a terminal with nothing to read.)
                NoAccount if self.phase == Start && self.key.is_some() && self.terminal.read(cx).holds_text() => {
                    self.phase = NoAccount;
                    self.reason = Reason::read(&bytes);
                    self.refused = true;
                    self.key = None;
                    self.sender = None;
                    self.epoch += 1;
                    self.terminal.update(cx, |term, cx| term.set_reads_only(true, cx));
                    cx.blur();
                }
                Standby | Renew | SaveFailed | NoAccount | AlreadyActive | InUse | Added | Replaced => {
                    self.phase = kind;
                    self.reason = Reason::read(&bytes);
                    self.terminal.update(cx, |term, cx| term.empty(cx));
                    if !matches!(kind, Standby | Renew | SaveFailed) {
                        self.key = None;
                        self.disconnect(cx);
                    }
                }
                _ => {}
            },
            Msg::Ended(epoch) if epoch == self.epoch => {
                self.key = None;
                self.disconnect(cx);
                self.phase = Exited;
            }
            Msg::Gone(epoch) if epoch == self.epoch => {
                self.disconnect(cx);
                if self.key.is_none() {
                    self.phase = NoAccount;
                    self.reason = Reason::Unopened;
                }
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
        if page(self) != before {
            olo_kit::reset_frame_scroll(cx);
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        use Kind::*;
        olo_kit::menu::offer(self, cx, |dlg, cx| vec![dlg.edit_menu(cx)]);
        let send = |kind| Msg::Send(kind, Zeroizing::new(Vec::new()));
        let cancel = |msg| Button::new("Cancel").on_click(cx.msg(msg));
        // Esc does what Cancel does. While the terminal has the keyboard it
        // takes Esc first, for the program.
        let escape = match self.phase {
            _ if self.refused || self.disconnected => Some(Msg::Dismiss),
            Start | Exited | SaveFailed => Some(Msg::Discard(Cancel)),
            NoAccount | AlreadyActive | InUse | Added | Replaced => Some(Msg::Dismiss),
            // (The buttons of the question about replacing take Esc themselves.)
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
        let again = |dismiss, retry| button_row().child(cancel(dismiss)).child(Button::new("Try Again").default(true).on_click(cx.msg(retry)));
        if self.shows_terminal() {
            // (What the program printed stands under the reason, in place of
            // what to do about it.)
            let (heading, buttons) = match self.phase {
                _ if self.refused => (self.reason.words(self.program).0, again(Msg::Dismiss, Msg::Again)),
                Exited => ("Sign-in ended".into(), button_row().child(cancel(Msg::Discard(Cancel))).child(Button::new("Save Account").default(true).on_click(cx.msg(send(Close))))),
                _ => ("Signing in".into(), button_row().child(cancel(Msg::Discard(Cancel)))),
            };
            col = col.child(StringView::new(heading).bold(true).wrap(true)).child(div().h(px(256.)).w_full().child(self.terminal.element())).child(buttons);
        } else {
            let close = || button_row().child(Button::new("Close").default(true).on_click(cx.msg(Msg::Dismiss)));
            let said = |title: &'static str, detail: &'static str| (title.into(), detail.into());
            let ((title, detail), buttons) = if self.disconnected {
                (
                    said("The sign-in terminal disconnected.", "Reconnect before the sign-in expires to continue."),
                    button_row().child(cancel(Msg::Dismiss)).child(Button::new("Reconnect").default(true).on_click(cx.msg(Msg::Again))),
                )
            } else {
                match self.phase {
                    SaveFailed => (said("Account Pool couldn’t save this sign-in.", "Cancel discards the unsaved sign-in."), again(Msg::Discard(Cancel), send(Retry))),
                    Standby | Renew => (
                        if self.phase == Renew {
                            said("Replace the sign-in for the active account?", "Account Pool will discard the old sign-in. The account will stay active.")
                        } else {
                            said("Replace the sign-in for this standby account?", "Account Pool will discard the old sign-in. The account will stay on standby.")
                        },
                        crate::keep_or_go(cx, Button::new("Replace").on_click(cx.msg(send(Confirm))), "Cancel", Msg::Discard(Decline)),
                    ),
                    AlreadyActive => (said("This account is already active.", "Account Pool kept the existing sign-in."), close()),
                    InUse => (said("A running program is using this account.", "The program keeps its account and continues working."), close()),
                    Added => (said("Account added", "Running programs keep their current accounts."), close()),
                    Replaced => (said("Saved sign-in replaced", "Account Pool discarded the old sign-in."), close()),
                    Exited => (said("Sign-in ended", "Try Again opens a new sign-in terminal."), again(Msg::Dismiss, Msg::Again)),
                    NoAccount => (self.reason.words(self.program), again(Msg::Dismiss, Msg::Again)),
                    _ => unreachable!(),
                }
            };
            let (icon, accent) =
                if !self.disconnected && matches!(self.phase, AlreadyActive | Added | Replaced) { ("info", crate::theme::palette().keyboard_navigation) } else { ("warning", olo_kit::widgets::WARNING_AMBER) };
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
    const TEST: &str = "private_login::private_bytes_never_go_with_a_window_on_move_or_reload";
    #[cfg(debug_assertions)]
    let invocation = crate::test_invocation::Invocation { marker: "ARMADA_TEST_LOGIN_DUMP", test: TEST, args: &["--exact", TEST] };
    #[cfg(debug_assertions)]
    if !invocation.is_child() {
        use tokio::io::AsyncReadExt as _;
        let home = crate::test_dir::TestDir::new("login");
        let dump = home.join("screen.json");
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        invocation.prepare(command.as_std_mut().env_clear());
        command
            .current_dir(&*home)
            .env("HOME", &*home)
            .env("TMPDIR", &*home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("XDG_RUNTIME_DIR", &*home)
            .env("OLO_ARMADA_TERM_DUMP", &dump)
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
    let Some(csd) = crate::projects::test_host::both_desktops("private_login::return_belongs_to_the_program_until_it_exits_then_saves_the_account") else { return };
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
        let buttons = crate::projects::test_host::dialog_buttons(&win, csd);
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
    let Some(csd) = crate::projects::test_host::both_desktops("private_login::a_sign_in_the_daemon_refuses_keeps_what_the_program_printed_and_tries_again") else { return };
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
    let buttons = crate::projects::test_host::dialog_buttons(&win, csd);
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
    let buttons = crate::projects::test_host::dialog_buttons(&win, csd);
    assert_eq!(buttons, [tr("Cancel")]);
    // Try Again uses a new terminal on the host even if the window never resized.
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        let grid = dlg.terminal.read(cx).grid();
        dlg.message(Msg::Incoming(dlg.epoch, Kind::Key, Zeroizing::new(vec![8; 32])), cx);
        dlg.message(Msg::Send(Kind::Input, Zeroizing::new(b"x".to_vec())), cx);
        tx.send(grid).unwrap();
    });
    let (cols, rows) = rx.recv_timeout(HANG_GUARD).unwrap().expect("measured sign-in terminal");
    let (kind, size) = Kind::read(&mut again).unwrap();
    assert_eq!(kind, Kind::Size);
    assert_eq!(size, terminal_size(cols, rows));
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
    let states: [(&[Kind], Kind); 5] = [
        (&[], Kind::Cancel),
        (&[Kind::Exited], Kind::Cancel),
        (&[Kind::Exited, Kind::SaveFailed], Kind::Cancel),
        (&[Kind::Exited, Kind::Standby], Kind::Decline),
        (&[Kind::Exited, Kind::Renew], Kind::Decline),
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
        olo_kit::lint::settle(&win);
        let cancel = olo_kit::lint::nodes(&win).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr("Cancel"))).expect("a Cancel button");
        let at = olo_kit::point(olo_kit::px(cancel.x + cancel.width / 2.), olo_kit::px(cancel.y + cancel.height / 2.));
        win.update(move |_, cx| {
            cx.headless_click(at);
        });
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

#[cfg(test)]
fn blocked_login_writer() -> (olo_kit::WindowHandle<Dialog>, UnixStream, usize) {
    use std::{io::Read, os::fd::AsRawFd, time::Duration};
    const HANG_GUARD: Duration = Duration::from_secs(75);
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
    (win, server, long)
}

#[test]
fn keys_typed_while_a_sign_in_paste_is_sending_arrive_in_order() {
    use std::io::Read as _;
    let _lint = olo_kit::lint::Lint::new();
    let (win, mut server, long) = blocked_login_writer();
    const KEYS: &[u8] = b"abcdefghijklmnopqrstuvwxyz\r";
    win.update(|dlg, cx| {
        for &key in KEYS {
            dlg.message(Msg::Send(Kind::Input, Zeroizing::new(vec![key])), cx);
        }
    });
    olo_kit::lint::settle(&win);
    server.read_exact(&mut vec![0; long]).unwrap();
    let mut heard = Vec::new();
    while heard.len() < KEYS.len() {
        let Ok((kind, bytes)) = Kind::read(&mut server) else { break };
        if kind == Kind::Input {
            heard.extend_from_slice(&bytes);
        }
    }
    win.close();
    assert_eq!(heard, KEYS, "typing disconnected the sign-in");
}

#[test]
fn cancel_reaches_the_daemon_ahead_of_a_full_queue() {
    use std::{io::Read, time::Duration};
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let _lint = olo_kit::lint::Lint::new();
    let (win, mut server, long) = blocked_login_writer();
    // Typing fills the queue behind it, then Cancel (what its button sends).
    let (tx, rx) = mpsc::channel();
    win.update(move |dlg, cx| {
        let queue = &dlg.sender.as_ref().expect("connected").queue;
        while queue.push(Kind::Input, Zeroizing::new(vec![b'q'; MAX_BYTES])) {}
        dlg.message(Msg::Discard(Kind::Cancel), cx);
        tx.send(()).unwrap();
    });
    rx.recv_timeout(HANG_GUARD).unwrap();
    // The socket still cannot take the rest of the first write. An app
    // leaving now must be able to stop waiting for it.
    assert!(!finish_within(Duration::ZERO));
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

// Tests of the dialog's Edit menu and its keys, and of a terminal whose
// program has ended. Each key profile runs in a process of its own,
// because the profile and the clipboard belong to the process.
#[cfg(test)]
mod edit_keys {
    use super::*;
    use olo_kit::{MouseButton, WindowHandle};
    use olo_protocol::shortcuts::Platform;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(75);

    // Opens a dialog for `program` that connects to `dials` sockets in
    // turn. Returns the window and the daemon's end of each socket, the
    // first already read past its Start.
    fn dialog(program: CliKind, dials: usize) -> (WindowHandle<Dialog>, Vec<UnixStream>) {
        let (apps, mut servers): (Vec<_>, Vec<_>) = (0..dials).map(|_| UnixStream::pair().unwrap()).unzip();
        for server in &servers {
            server.set_read_timeout(Some(WAIT)).unwrap();
        }
        let sockets = Mutex::new(apps.into_iter().rev().collect::<Vec<_>>());
        let win = open_window(options(program), move |cx| Dialog::new(program,
            Arc::new(move || sockets.lock().unwrap().pop().ok_or(io::ErrorKind::NotConnected.into())), cx));
        assert_eq!(Kind::read(&mut servers[0]).unwrap().0, Kind::Start);
        (win, servers)
    }

    // Runs `f` on the dialog and returns its answer once the window has
    // drawn the result.
    fn on<R: Send + 'static>(win: &WindowHandle<Dialog>, f: impl FnOnce(&mut Dialog, &mut Cx<Dialog>) -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        win.update(move |dlg, cx| {
            let answer = f(dlg, cx);
            cx.after_flush(move |_| { let _ = tx.send(answer); });
        });
        rx.recv_timeout(WAIT).expect("the window answers")
    }

    fn from_daemon(win: &WindowHandle<Dialog>, kind: Kind, bytes: &[u8]) {
        let bytes = bytes.to_vec();
        on(win, move |dlg, cx| dlg.message(Msg::Incoming(dlg.epoch, kind, Zeroizing::new(bytes)), cx));
    }

    // Returns the next message the daemon hears, skipping the terminal's
    // sizes.
    fn heard(server: &mut UnixStream) -> (Kind, Vec<u8>) {
        loop {
            let (kind, bytes) = Kind::read(&mut *server).unwrap();
            if kind != Kind::Size { return (kind, bytes.to_vec()) }
        }
    }

    #[test]
    fn a_sign_in_that_adds_no_account_says_why_and_what_helps() {
        // How far the sign-in got before the host gave up.
        const UNOPENED: &[Kind] = &[];
        const STARTED: &[Kind] = &[Kind::Key];
        const RUNNING: &[Kind] = &[Kind::Key, Kind::Output];
        const ENDED: &[Kind] = &[Kind::Key, Kind::Output, Kind::Exited];
        // The reason as it goes on the wire, where a host and an app of
        // two releases must read it alike. None: the host closes the
        // connection.
        type Sent = Option<&'static [u8]>;
        const AGAIN: &str = "Try Again opens a new sign-in terminal.";
        use CliKind::{Antigravity, Claude, Codex};
        let _lint = olo_kit::lint::Lint::new();
        // (Over a terminal that keeps what the program printed, the window
        // shows no advice.)
        let cases: [(CliKind, &[Kind], Sent, &str, &str); 24] = [
            (Claude, RUNNING, Some(&[1]), "Sign-in timed out after 10 minutes.", ""),
            (Claude, ENDED, Some(&[1]), "Sign-in timed out after 10 minutes.", AGAIN),
            (Codex, RUNNING, Some(&[2]), "The scheduler stopped sign-in.", ""),
            (Codex, ENDED, Some(&[2]), "The scheduler stopped sign-in.", AGAIN),
            (Claude, STARTED, Some(&[3]), "The sign-in program couldn’t start.", "Check that Claude Code is installed on the host, then try again."),
            (Claude, UNOPENED, Some(&[4]), "Account Pool isn’t ready on the host.", "Check that Token Manager is running there and the disk has free space, then try again."),
            (Codex, UNOPENED, Some(&[5]), "Another change to Codex accounts is in progress.", "Wait for it to finish, then try again."),
            (Antigravity, RUNNING, Some(&[6]), "Antigravity didn’t finish signing in.", ""),
            (Claude, ENDED, Some(&[6]), "Claude Code didn’t finish signing in.", AGAIN),
            (Claude, ENDED, Some(&[7]), "Account Pool found no Claude Code sign-in to save.", "Try again. If Claude Code says it signed in, update Olo on the host."),
            (Claude, ENDED, Some(&[8]), "Account Pool can’t read this Claude Code sign-in.", "Update Olo and Claude Code on the host, then try again."),
            (Claude, ENDED, Some(&[9]), "Claude Code didn’t say which account signed in.", AGAIN),
            (Claude, ENDED, Some(&[10]), "This sign-in names two different accounts or organizations.", AGAIN),
            (Codex, ENDED, Some(&[11]), "Account Pool doesn’t take this kind of Codex account.", "Try again with a subscription account, not an API key."),
            (Antigravity, ENDED, Some(&[11]), "Account Pool doesn’t take this kind of Antigravity account.", "Try again with a personal Google account."),
            (Codex, ENDED, Some(&[12]), "Token Manager already has this sign-in.", "Remove it from Token Manager, then try again."),
            (Codex, ENDED, Some(&[13]), "The host’s Codex accounts changed during sign-in.", "Check them in Providers, then try again."),
            (Claude, ENDED, Some(&[14]), "Account Pool stopped answering.", "It may have saved the account. Check Providers before you try again."),
            // An older host gives no reason.
            (Claude, RUNNING, Some(&[]), "No account added", ""),
            (Claude, ENDED, Some(&[]), "No account added", "The host didn’t say why. Update Olo on the host, then try again."),
            // A newer one can give a reason that this app has no words for.
            (Claude, RUNNING, Some(&[200]), "No account added", ""),
            (Claude, ENDED, Some(&[200]), "No account added", "Update Olo on this computer to see the host’s reason, then try again."),
            (Claude, UNOPENED, Some(&[200]), "No account added", "Update Olo on this computer to see the host’s reason, then try again."),
            (Codex, UNOPENED, None, "The sign-in terminal couldn’t open.", "Check that the host is connected and has no other Codex sign-in open, then try again."),
        ];
        for (program, reached, sent, title, advice) in cases {
            let (win, servers) = dialog(program, 1);
            for &kind in reached {
                let bytes: &[u8] = match kind {
                    Kind::Key => &[7; 32],
                    Kind::Output => b"fictional words\r\n",
                    _ => &[],
                };
                kind.send(&servers[0], bytes).unwrap();
            }
            match sent {
                Some(why) => Kind::NoAccount.send(&servers[0], why).unwrap(),
                None => drop(servers),
            }
            olo_kit::lint::until_drawn(&win, "the outcome", |dlg, _| dlg.phase == Kind::NoAccount || dlg.disconnected);
            let nodes = olo_kit::lint::nodes(&win);
            let shows = |text: &str| nodes.iter().any(|n| n.name.as_deref() == Some(text) && n.enabled);
            let terminal = nodes.iter().any(|n| n.role == "Terminal");
            assert!(shows(title) && shows("Try Again"), "{program:?} after {reached:?}, told {sent:?}: {nodes:?}");
            assert!(if terminal { advice.is_empty() } else { shows(advice) }, "{program:?} after {reached:?}, told {sent:?}: {nodes:?}");
            win.close();
        }
    }

    #[test]
    fn reconnect_offers_try_again_only_after_the_host_confirms_the_sign_in_ended() {
        use olo_armada_proto::{
            AuthLevel, Request, ResponseData, RpcEnvelope, RpcReply, UserIdentity,
            provider_accounts::{Command, REVISION},
        };
        use serde_json::json;
        use std::io::{BufRead as _, BufReader, Write as _};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("private-login-reconnect");
        let sock_path = dir.join("daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        let (told, requests) = mpsc::channel();
        let _host = crate::projects::test_host::listen(listener, move |listening| {
            let mut checks = 0;
            for mut peer in listening.incoming().map_while(Result::ok) {
                peer.set_read_timeout(Some(WAIT)).unwrap();
                let mut reader = BufReader::new(&peer);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.starts_with(wire::HEADER) {
                    let (kind, bytes) = Kind::read(&mut reader).unwrap();
                    if kind == Kind::Start {
                        Kind::Key.send(&peer, &[8; 32]).unwrap();
                    } else {
                        assert!(kind == Kind::Attach && bytes[..] == [8; 32]);
                    }
                    told.send(kind).unwrap();
                    continue;
                }
                let env: RpcEnvelope = serde_json::from_str(&line).unwrap();
                assert!(matches!(env.request, Request::ProviderAccounts(Command::List { .. })));
                checks += 1;
                let phase = if checks == 1 { "signing_in" } else { "ready" };
                let snapshot = serde_json::from_value(json!({"revision":REVISION,"programs":[{
                    "cli":"codex","mode":"account_pool","phase":phase,"generation":2,
                    "counts":{"runs":0,"paused":0,"missing":0,"projects":0,"jobs":0,"pending":0,"saved":0,"stopped":0},
                    "actions":["add"],"fault":false,"accounts":[]
                }]}))
                .unwrap();
                let reply = RpcReply::ok(env.id, ResponseData::ProviderAccounts(snapshot));
                writeln!(peer, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            }
        });
        let user = UserIdentity { handle: "ana".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path, user: user.clone(), next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let host = serde_json::from_value(json!({"id":"one","label":"One","address":"local"})).unwrap();
        let mut dialogs = Vec::new();
        open(&mut dialogs, CliKind::Codex, TermLook::default(), host, user, move |_, _| Some((conn.clone(), "fixture".into(), Some(2))));
        let win = &dialogs[0].window;
        let heard = || requests.recv_timeout(WAIT).unwrap();
        assert_eq!(heard(), Kind::Start);
        for _ in 0..2 {
            olo_kit::lint::until_drawn(win, "a lost sign-in", |d, _| d.disconnected);
            on(win, |d, cx| d.message(Msg::Again, cx));
            assert_eq!(heard(), Kind::Attach);
        }
        olo_kit::lint::until_drawn(win, "the reconnect outcome", |d, _| !d.shows_terminal());
        assert!(olo_kit::lint::nodes(win).iter().any(|n| n.name.as_deref() == Some(olo_kit::words::tr("Try Again")) && n.enabled), "Reconnect offered a sign-in that already ended");
        assert!(requests.try_recv().is_err());
        on(win, |d, cx| d.message(Msg::Again, cx));
        assert_eq!(heard(), Kind::Start);
        win.close();
    }

    #[test]
    fn closing_armada_after_a_reconnect_cancels_the_private_sign_in() {
        let _lint = olo_kit::lint::Lint::new();
        let (win, mut peers) = dialog(CliKind::Codex, 2);
        from_daemon(&win, Kind::Key, &[7; 32]);
        drop(peers.remove(0));
        olo_kit::lint::until_drawn(&win, "the lost connection", |dlg, _| dlg.disconnected);
        on(&win, |dlg, cx| dlg.message(Msg::Again, cx));
        assert_eq!(heard(&mut peers[0]), (Kind::Attach, vec![7; 32]));
        from_daemon(&win, Kind::Key, &[7; 32]);
        // Closing the whole app disposes the dialog without its Cancel button.
        win.close();
        assert_eq!(heard(&mut peers[0]).0, Kind::Cancel);

        // During an upgrade exec replaces the app with the dialog still open.
        let (win, mut peers) = dialog(CliKind::Codex, 1);
        from_daemon(&win, Kind::Key, &[8; 32]);
        assert!(on(&win, |dlg, cx| dlg.save_state(cx).is_none()));
        finish();
        assert_eq!(heard(&mut peers[0]).0, Kind::Cancel);
        win.close();
    }

    // Lists each Edit menu item by its command, with whether it is on and
    // the chord that presses it under the current key profile.
    fn edit_items(win: &WindowHandle<Dialog>) -> Vec<(String, bool, String)> {
        on(win, |dlg, cx| {
            let mut menus = vec![dlg.edit_menu(cx)];
            olo_kit::menu::resolve(&mut menus, olo_kit_base::keys::terminal_app());
            menus[0].items.iter().filter_map(|item| match item {
                olo_kit::MenuItem::Action(a) => {
                    let s = a.shortcut.expect("an item with keys");
                    let key = olo_kit::keys::key_name(s.key).expect("a key with a name");
                    let chord = format!("{}{}{}{key}", if s.command { "ctrl-" } else { "" }, if s.alt { "alt-" } else { "" }, if s.shift { "shift-" } else { "" });
                    Some((a.command.to_string(), a.enabled, chord))
                }
                _ => None,
            }).collect()
        })
    }

    fn enabled(win: &WindowHandle<Dialog>) -> Vec<(String, bool)> {
        edit_items(win).into_iter().map(|(command, on, _)| (command, on)).collect()
    }

    // Presses and lets go the chord of the Edit item for `command`, as
    // `platform`'s keys send it. With a Mac's keys, ⌘ is the right Ctrl.
    fn press(win: &WindowHandle<Dialog>, platform: Platform, command: &str) {
        let chord = edit_items(win).into_iter().find(|(c, ..)| c == command).expect("an Edit item").2;
        let (tx, rx) = mpsc::channel();
        win.update(move |_, cx| tx.send(if platform == Platform::Windows { cx.headless_key(&chord) } else { cx.headless_command_key(&chord) }).unwrap());
        rx.recv_timeout(WAIT).unwrap().recv_timeout(WAIT).unwrap();
        on(win, |_, _| ());
    }

    // Presses `name` without waiting for the window to draw, because Esc
    // may close it. The test reads what the key did from the daemon.
    fn key(win: &WindowHandle<Dialog>, name: &'static str) {
        let (tx, rx) = mpsc::channel();
        win.update(move |_, cx| tx.send(cx.headless_key(name)).unwrap());
        rx.recv_timeout(WAIT).unwrap().recv_timeout(WAIT).unwrap();
    }

    // Returns the clipboard's text. With no display, the clipboard is
    // this process's own.
    fn clipboard() -> Option<String> {
        let (tx, rx) = mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| { let _ = tx.send(item.and_then(|i| i.text())); });
        rx.recv_timeout(WAIT).expect("the clipboard answers")
    }

    fn closed(win: &WindowHandle<Dialog>) -> bool {
        let (tx, rx) = mpsc::channel();
        win.update(move |_, _| tx.send(()).unwrap());
        rx.recv_timeout(WAIT) == Err(mpsc::RecvTimeoutError::Disconnected)
    }

    #[test]
    fn each_final_sign_in_card_says_its_outcome_and_closes_with_escape() {
        let _lint = olo_kit::lint::Lint::new();
        let mut stayed = Vec::new();
        for (result, said) in [
            (Kind::Added, "Account added"),
            (Kind::Replaced, "Saved sign-in replaced"),
            (Kind::AlreadyActive, "This account is already active."),
            (Kind::InUse, "A running program is using this account."),
        ] {
            let (win, _server) = dialog(CliKind::Claude, 1);
            from_daemon(&win, Kind::Key, &[7; 32]);
            from_daemon(&win, Kind::Exited, &[]);
            from_daemon(&win, result, &[]);
            assert!(olo_kit::lint::nodes(&win).iter().any(|n| n.name.as_deref() == Some(olo_kit::words::tr(said))), "no card says “{said}”");
            key(&win, "escape");
            if !closed(&win) {
                stayed.push(result);
                win.close();
            }
        }
        assert!(stayed.is_empty(), "Escape left these cards open: {stayed:?}");
    }

    #[test]
    fn the_sign_in_outcome_starts_at_the_left_edge_after_scrolling_the_terminal() {
        let _lint = olo_kit::lint::Lint::new();
        let (app, mut server) = UnixStream::pair().unwrap();
        server.set_read_timeout(Some(WAIT)).unwrap();
        let socket = Mutex::new(Some(app));
        let mut opts = options(CliKind::Claude);
        // Exceed the headless screen's width as the dialog does on a
        // narrow display. The Frame supplies the horizontal scroll bar.
        opts.size.0 = 1600.0;
        let win = open_window(opts, move |cx| Dialog::new(CliKind::Claude, Arc::new(move || socket.lock().unwrap().take().ok_or(io::ErrorKind::NotConnected.into())), cx));
        assert_eq!(Kind::read(&mut server).unwrap().0, Kind::Start);
        from_daemon(&win, Kind::Key, &[7; 32]);
        from_daemon(&win, Kind::Exited, &[]);
        olo_kit::lint::settle(&win);
        let offset = || olo_kit::lint::drawn(&win, |cx| olo_kit::lint::frame_scroll(cx.window_id()).unwrap().0.x);
        on(&win, |_, cx| cx.headless_wheel(olo_kit::point(px(30.), px(32.)), olo_kit::point(px(320.), px(0.)))).recv_timeout(WAIT).unwrap();
        assert_ne!(offset(), px(0.), "the terminal never scrolled");
        from_daemon(&win, Kind::NoAccount, &[]);
        olo_kit::lint::settle(&win);
        let card = offset();
        win.close();
        assert_eq!(card, px(0.), "the outcome inherited the terminal's scroll position");
    }

    fn items(on: [bool; 3]) -> Vec<(String, bool)> {
        EDIT.into_iter().zip(on).map(|(c, on)| (c.to_owned(), on)).collect()
    }

    const EDIT: [&str; 3] = ["terminal.copy", "terminal.paste", "terminal.select_all"];

    // What the dialog answers an agent that runs `command` (the kit gives
    // an agent's command to `View::command` whether or not its item is on).
    fn agent_runs(win: &WindowHandle<Dialog>, command: &'static str) -> bool {
        on(win, move |dlg, cx| dlg.command(command, cx))
    }

    #[test]
    fn the_edit_keys_copy_paste_and_select_the_terminals_text() {
        let Some(platform) = crate::command_keys::keys_of_run("private_login::edit_keys::the_edit_keys_copy_paste_and_select_the_terminals_text") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let (win, mut servers) = dialog(CliKind::Antigravity, 1);
        let server = &mut servers[0];
        from_daemon(&win, Kind::Key, &[7; 32]);
        // The link is longer than a row, so the terminal wraps it.
        let link = format!("https://sign-in.invalid/{}", "fictional-".repeat(16));
        from_daemon(&win, Kind::Output, link.as_bytes());
        assert!(!agent_runs(&win, "terminal.copy"), "an agent's Copy with nothing selected");
        // With nothing selected, Copy's chord goes to the program as its
        // interrupt.
        press(&win, platform, "terminal.copy");
        assert_eq!(heard(server), (Kind::Input, b"\x03".to_vec()), "Copy with nothing selected");
        // Select All and then Copy put the whole link on the clipboard, with
        // no break where it wrapped, and send the program nothing.
        press(&win, platform, "terminal.select_all");
        press(&win, platform, "terminal.copy");
        assert_eq!(clipboard().as_deref().map(str::trim_end), Some(link.as_str()));
        // Paste types the clipboard's text, with no ^V before it.
        olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("fictional-code".into()));
        assert_eq!(clipboard().as_deref(), Some("fictional-code"));
        assert_eq!(enabled(&win), items([true, true, true]));
        press(&win, platform, "terminal.paste");
        assert_eq!(heard(server), (Kind::Input, b"fictional-code".to_vec()), "what Paste typed");
        // A Return typed while a paste is still on its way waits behind it.
        // (The terminal's clock stands still from here, so the paste can't
        // run out of time on a slow run.)
        let reply = on(&win, |dlg, cx| dlg.terminal.update(cx, |t, cx| {
            t.redraw_time = Some(std::time::Instant::now());
            t.text_reply(cx)
        }));
        key(&win, "enter");
        // Once the program has ended, neither the late paste nor the Return
        // behind it reaches the daemon. Paste is off and its chord sends the
        // daemon nothing. Esc now belongs to the dialog, so Cancel is the
        // next message the daemon hears.
        from_daemon(&win, Kind::Exited, &[]);
        reply(crate::transfers::Clipboard::Text("fictional-late".into()));
        on(&win, |_, _| ());
        assert_eq!(enabled(&win), items([true, false, true]));
        assert!(!agent_runs(&win, "terminal.paste"), "an agent's Paste in an ended sign-in");
        press(&win, platform, "terminal.paste");
        key(&win, "escape");
        assert_eq!(heard(server).0, Kind::Cancel, "what the daemon heard once the program had ended");
        assert!(closed(&win));
        // Over a card, every Edit item is off and Paste's chord sends
        // nothing.
        let (win, mut servers) = dialog(CliKind::Antigravity, 1);
        let server = &mut servers[0];
        for kind in [Kind::Key, Kind::Exited, Kind::SaveFailed] {
            from_daemon(&win, kind, if kind == Kind::Key { &[7; 32] } else { &[] });
        }
        assert_eq!(enabled(&win), items([false, false, false]));
        for command in EDIT {
            assert!(!agent_runs(&win, command), "an agent's {command} over a card");
        }
        press(&win, platform, "terminal.paste");
        key(&win, "escape");
        assert_eq!(heard(server).0, Kind::Cancel, "what the daemon heard after Paste over a card");
        assert!(closed(&win));
    }

    #[test]
    fn an_ended_sign_ins_terminal_selects_without_taking_the_keyboard() {
        let Some(platform) = crate::command_keys::keys_of_run("private_login::edit_keys::an_ended_sign_ins_terminal_selects_without_taking_the_keyboard") else { return };
        let _lint = olo_kit::lint::Lint::new();
        // Runs once after Exited and once after a refusal that kept what the
        // program printed.
        for refused in [false, true] {
            let (win, mut servers) = dialog(CliKind::Antigravity, 2);
            from_daemon(&win, Kind::Key, &[7; 32]);
            from_daemon(&win, Kind::Output, b"Error: fictional refusal\r\n");
            from_daemon(&win, if refused { Kind::NoAccount } else { Kind::Exited }, &[]);
            assert!(!terminal_focused(&win));
            // An agent can't give the ended terminal the keyboard either.
            on(&win, |_, cx| {
                let terminal = cx.agent_nodes().iter().position(|n| n.role == "Terminal").expect("the terminal");
                cx.focus_agent_node(terminal);
            });
            assert!(!terminal_focused(&win), "an agent gave the ended terminal the keyboard (refused: {refused})");
            // A drag over the first word selects it and leaves the keyboard
            // where it was.
            let (from, to) = on(&win, |dlg, cx| {
                let terminal = dlg.terminal.read(cx);
                (terminal.cell_middle(0, 0), terminal.cell_middle(5, 0))
            });
            let pointer = |at, held| on(&win, move |_, cx| cx.headless_move(at, held, Default::default())).recv_timeout(WAIT).unwrap();
            let button = |at, down| on(&win, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
            pointer(from, None);
            button(from, true);
            pointer(to, Some(MouseButton::Left));
            button(to, false);
            on(&win, |_, _| ());
            assert!(!terminal_focused(&win), "a drag in the ended terminal took the keyboard (refused: {refused})");
            press(&win, platform, "terminal.copy");
            assert_eq!(clipboard().as_deref(), Some("Error:"), "what Copy took of the drag (refused: {refused})");
            // Return presses the default button, Save Account or Try Again.
            key(&win, "enter");
            if refused {
                assert_eq!(Kind::read(&mut servers[1]).unwrap().0, Kind::Start, "Return after a click didn't try again");
                // The new sign-in's terminal takes typing again.
                from_daemon(&win, Kind::Key, &[7; 32]);
                assert!(terminal_focused(&win));
                key(&win, "enter");
                assert_eq!(heard(&mut servers[1]).0, Kind::Input, "Try Again's terminal stayed read only");
                win.update(|_, cx| cx.close_window());
            } else {
                assert_eq!(heard(&mut servers[0]).0, Kind::Close, "Return after a click didn't save the account");
                // Esc does what Cancel does.
                key(&win, "escape");
                assert_eq!(heard(&mut servers[0]).0, Kind::Cancel);
                assert!(closed(&win), "Esc after a click left the ended sign-in open");
            }
        }
    }
}
