//! sudo's password in a window (olo_sudo.rs is the other side). Terminal
//! puts `olo-sudo`, as `sudo`, first on its shells' PATH and listens for
//! it here. When sudo needs a password, an alert opens over the window of
//! the tab it came from, saying who's asking (a coding agent by name) and
//! the command, and relays sudo's conversation: the face and Touch ID
//! where PAM has them, a security key and the password, at once
//! (olo-sudo's two checks). Cancel, Escape or the close box says no.

use std::{
    io::{BufRead, BufReader, Write},
    os::{
        fd::AsRawFd,
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use olo_kit::{
    Child, ClickEvent, Element, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, Styled as _, WindowCx, div, metrics as m, px, style,
    widgets::{self, Button, Conversation, ConversationField, TextField},
};
use olo_kit_base::Proxy;

use zeroize::{Zeroize, Zeroizing};

use crate::{
    Terminal, Win,
    agent::Agent,
    sudo_wire::{self, Ask, Reply},
    ui::{Cx, FieldSpec, Shell, ShellCx, WindowId, WindowOptions, on, terminal},
    wire,
};

const WIDTH: u32 = 420;
const ICON: &str = "authentication";
/// The password field's label column, as in the polkit agent's.
const DIVIDER: f32 = 72.0;
/// Lines of the command shown before it's cut short.
const COMMAND_ROWS: usize = 3;
/// Room around the command in its box.
const PAD: f32 = 4.0;

pub(crate) fn window_options() -> WindowOptions {
    let field = FieldSpec { password: true, entered: Some(|t, cx, id| t.sudo_choice(cx, id, Choice::Authenticate)), ..Default::default() };
    WindowOptions::dialog("sudo", WIDTH, 120).field(field)
}

/// Where olo-sudo finds us (one per display).
pub fn socket_path() -> PathBuf {
    wire::runtime_dir().join(format!("olo-terminal-sudo-{}.sock", wire::display()))
}

/// Where the `sudo` that is olo-sudo is.
fn bin_dir() -> PathBuf {
    wire::runtime_dir().join(format!("olo-terminal-bin-{}", wire::display()))
}

/// Make the `sudo` that is olo-sudo (the one beside us) and put it first
/// on new shells' PATH, with where we listen. Without olo-sudo, shells
/// get sudo as it is.
pub fn shell_env(env: &mut Vec<(String, String)>) {
    let Some(ours) = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("olo-sudo"))).filter(|p| p.exists()) else { return };
    let dir = bin_dir();
    let link = dir.join("sudo");
    if std::fs::read_link(&link).ok().as_deref() != Some(ours.as_path()) {
        let tmp = dir.join(".sudo.new");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::remove_file(&tmp);
        if let Err(e) = std::os::unix::fs::symlink(&ours, &tmp).and_then(|_| std::fs::rename(&tmp, &link)) {
            tracing::warn!(?e, "sudo: can't put olo-sudo on the shells' PATH");
            return;
        }
    }
    // xdg-open (and $BROWSER) is olo-open, beside us: a link opens in the
    // default browser on its own, and the command that opened it carries
    // on (gh auth login waited for Firefox to quit).
    let opener = ours.with_file_name("olo-open");
    if opener.exists() {
        let link = dir.join("xdg-open");
        if std::fs::read_link(&link).ok().as_deref() != Some(opener.as_path()) {
            let tmp = dir.join(".xdg-open.new");
            let _ = std::fs::remove_file(&tmp);
            if std::os::unix::fs::symlink(&opener, &tmp).and_then(|_| std::fs::rename(&tmp, &link)).is_err() {
                tracing::warn!("can't put olo-open on the shells' PATH as xdg-open");
            }
        }
        env.retain(|(k, _)| k != "BROWSER");
        env.push(("BROWSER".into(), link.to_string_lossy().into_owned()));
    }
    let dir = dir.to_string_lossy().into_owned();
    let old = env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone()).unwrap_or_default();
    let path = std::iter::once(dir.as_str()).chain(old.split(':').filter(|d| !d.is_empty() && *d != dir)).collect::<Vec<_>>().join(":");
    env.retain(|(k, _)| k != "PATH" && k != sudo_wire::SOCKET_ENV);
    env.push(("PATH".into(), path));
    env.push((sudo_wire::SOCKET_ENV.into(), socket_path().to_string_lossy().into_owned()));
}

/// What the listener hears, for the app.
pub enum Event {
    /// A sudo wants a password: from process `pid`, answered on `stream`;
    /// `approval` while requests are approved without asking (always,
    /// when `quiet`: `sudo -n`, which no window may answer).
    Begin {
        conn: u64,
        pid: i32,
        stream: UnixStream,
        args: Vec<String>,
        tty: bool,
        quiet: bool,
        approval: Option<Approval>,
    },
    Said(u64, Ask),
    /// It went (done, or stopped).
    Gone(u64),
    /// PAM takes a fingerprint first.
    Touch(u64),
    /// A security key set up is plugged in, and waits for a touch.
    KeyWaiting(u64),
    /// The security key's answer: the password, or why not.
    Key(u64, Result<Zeroizing<String>, String>),
}

/// Listen for olo-sudo, on a thread of its own.
pub fn listen(proxy: Proxy) {
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(?e, path = %path.display(), "sudo: can't listen");
            return;
        }
    };
    let spawned = std::thread::Builder::new().name("sudo".into()).spawn(move || {
        for (conn, s) in (1..).zip(listener.incoming().flatten()) {
            let Some(pid) = peer(&s) else { continue };
            let proxy = proxy.clone();
            std::thread::spawn(move || serve(proxy, conn, pid, s));
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(?e, "sudo: no thread to listen on");
    }
}

/// The peer's pid, if it is olo-sudo run by this user.
fn peer(s: &UnixStream) -> Option<i32> {
    // SAFETY: a zeroed ucred is valid; getsockopt fills it.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len are valid for getsockopt to write.
    let r = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    // SAFETY: getuid can't fail.
    if r != 0 || cred.uid != unsafe { libc::getuid() } {
        return None;
    }
    let exe = std::fs::read_link(format!("/proc/{}/exe", cred.pid)).ok()?;
    let exe = exe.to_string_lossy();
    let name = Path::new(exe.strip_suffix(" (deleted)").unwrap_or(&exe)).file_name()?.to_owned();
    (name == "olo-sudo").then_some(cred.pid)
}

fn serve(proxy: Proxy, conn: u64, pid: i32, s: UnixStream) {
    let Ok(stream) = s.try_clone() else { return };
    let mut lines = BufReader::new(s).lines();
    let Some(Ok(Ask::Begin { args, tty, quiet, .. })) = lines.next().map(|l| l.map(|l| serde_json::from_str(&l))).and_then(Result::ok) else { return };
    let approval = if tty && !WINDOW_FOR_TYPED.load(Ordering::Relaxed) && !quiet { None } else { approval() };
    // `sudo -n` asks no one: in only while approved without asking.
    if quiet && approval.is_none() {
        let mut out = stream;
        let _ = out.write_all(&crate::sudo_wire::line(&Reply::Pass));
        return;
    }
    proxy.send(Event::Begin { conn, pid, stream, args, tty, quiet, approval });
    let p = proxy.clone();
    std::thread::spawn(move || {
        if touch_first() {
            p.send(Event::Touch(conn));
        }
    });
    for l in lines.map_while(Result::ok) {
        if let Ok(a) = serde_json::from_str::<Ask>(&l) {
            proxy.send(Event::Said(conn, a));
        }
    }
    proxy.send(Event::Gone(conn));
}

/// Settings ▸ Ask for sudo Passwords in a Window, for the listener.
pub static WINDOW_FOR_TYPED: AtomicBool = AtomicBool::new(true);

/// While requests are approved without asking (app_server's
/// approve.rs): the password it was turned on with, and the fingerprint
/// sensor, held meanwhile when sudo's PAM would wait on it first, so it
/// goes straight to the password.
pub struct Approval {
    pub secret: Zeroizing<String>,
    _held: Option<olo_system::fingerprint::Held>,
}

/// The approval, if requests are approved without asking now (app_server
/// tells only Olo's Terminal). Blocks: call it off the UI thread.
fn approval() -> Option<Approval> {
    let reply = olo_protocol::Client::connect().ok()?.request(&olo_protocol::Request::AutoApproveSecret).ok()?;
    let olo_protocol::Reply::Secret { password } = reply else { return None };
    let secret = Zeroizing::new(password);
    let held = touch_first().then(|| olo_system::auth::current_user().and_then(|u| olo_system::fingerprint::hold(&u).ok())).flatten();
    Some(Approval { secret, _held: held })
}

/// Whether sudo's PAM asks for a fingerprint first, and there are some.
fn touch_first() -> bool {
    // Tests leave fprintd alone: no sensor wanted, or a stand-in sudo
    // (not the PAM read here).
    if std::env::var_os("OLO_NO_FINGERPRINT").is_some() || cfg!(debug_assertions) && std::env::var_os("OLO_SUDO_REAL").is_some() {
        return false;
    }
    olo_system::fingerprint::pam_uses_reader("sudo") && olo_system::auth::current_user().is_some_and(|u| olo_system::fingerprint::enrolled(&u).unwrap_or(false))
}

/// `pid`'s parents, nearest first.
pub fn ancestors(pid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let mut p = pid;
    while out.len() < 64 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) else { break };
        // After the name, which is in brackets and may hold anything.
        let Some(ppid) = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<i32>().ok()) else { break };
        if ppid <= 1 {
            break;
        }
        out.push(ppid);
        p = ppid;
    }
    out
}

/// One sudo's request, in its alert.
pub struct Request {
    pub conn: u64,
    stream: UnixStream,
    /// The coding agent asking, if one is.
    who: Option<Agent>,
    /// The tab it's in.
    tab: Option<String>,
    /// As typed: `sudo …`.
    command: String,
    pub conv: Conversation,
    /// Approved without asking: the password is given at sudo's prompt
    /// (once: should it be asked again, a window asks the person, unless
    /// `quiet`).
    pub approval: Option<Approval>,
    /// `sudo -n`: never asks the person.
    pub quiet: bool,
    answered: bool,
    /// A touch of a security key waited for while the window is up
    /// (stopped when it goes), and the password it gave, till sudo asks.
    key: Option<olo_fido::Touch>,
    key_password: Option<Zeroizing<String>>,
    /// What the window can be answered with besides typing: the finger
    /// first (PAM's own order), the finger alongside the password
    /// (olo-sudo's second check asks while the first listens), a key.
    fingerprint: bool,
    finger_too: bool,
    key_waiting: bool,
    /// The error showing is the finger's (said while no answer was being
    /// checked), to go when it stops listening.
    finger_error: bool,
}

/// How a request approved without asking goes.
pub enum Approved {
    Waiting,
    /// sudo is done: it said yes, or no.
    Done(bool),
    /// It wants the password again: ask the person, in a window.
    AskPerson,
}

pub enum Choice {
    Authenticate,
    Cancel,
}

impl Request {
    pub fn new(conn: u64, stream: UnixStream, args: &[String], who: Option<Agent>, tab: Option<String>) -> Request {
        let command = std::iter::once("sudo".to_owned()).chain(args.iter().map(|a| crate::shell_quote(a))).collect::<Vec<_>>().join(" ");
        Request {
            conn,
            stream,
            who,
            tab,
            command,
            conv: Conversation::default(),
            approval: None,
            quiet: false,
            answered: false,
            key: None,
            key_password: None,
            fingerprint: false,
            finger_too: false,
            key_waiting: false,
            finger_error: false,
        }
    }

    /// Who asked for what, in English for the log.
    pub fn summary(&self) -> String {
        let who = self.who.map_or("sudo", |a| a.name());
        let tab = self.tab.as_ref().map(|t| format!(" (in “{t}”)")).unwrap_or_default();
        format!("{who}{tab}: {}", self.command)
    }

    pub fn result_note(&self, ok: bool) -> olo_kit_base::notify::Note {
        let title = if ok { olo_kit::words::tr("Approved without asking") } else { olo_kit::words::tr("sudo said no") };
        let who = self.who.map_or("sudo", |a| a.name());
        let source = match &self.tab {
            Some(tab) => olo_kit::tr!("{} (in “{}”)", who, tab),
            None => who.to_owned(),
        };
        let mut note = olo_kit_base::notify::Note::new(title).body(format!("{source}: {}", self.command));
        note.silent = true;
        note
    }

    /// Approved without asking, what sudo said, and what comes of it.
    pub fn approved(&mut self, a: Ask) -> Approved {
        match a {
            Ask::Prompt(_) if !self.answered => {
                let secret = self.approval.as_ref().map(|a| a.secret.to_string()).unwrap_or_default();
                let mut r = Reply::Answer(secret);
                self.reply(&r);
                if let Reply::Answer(a) = &mut r {
                    a.zeroize();
                }
                self.answered = true;
                Approved::Waiting
            }
            Ask::Info(_) | Ask::Finger(_) | Ask::Begin { .. } => Approved::Waiting,
            Ask::Done(ok) => Approved::Done(ok),
            // Asked again, or an error: not the password it should be.
            said @ (Ask::Prompt(_) | Ask::Error(_)) => {
                self.approval = None;
                self.said(said);
                Approved::AskPerson
            }
        }
    }

    pub fn message(&self) -> String {
        // The tab's name last: it is the part that wraps.
        let tab = self.tab.as_ref().map(|t| format!(" in “{t}”")).unwrap_or_default();
        match self.who {
            Some(a) => olo_kit::tr!("{} wants to run this with sudo{}:", a.name(), tab),
            None => olo_kit::tr!("sudo needs your password to run this{}:", tab),
        }
    }

    /// Forgets what was typed in its window `id` (the field is its
    /// window's view's).
    pub fn clear(&mut self, cx: &mut Cx, id: Option<WindowId>) {
        if let Some(id) = id {
            drop(zeroized(cx.take_field_text(id)));
            cx.with_window(id, |sh, cx| sh.clear_field(cx));
        }
    }

    pub fn reply(&mut self, r: &Reply) {
        let mut line = sudo_wire::line(r);
        let _ = self.stream.write_all(&line);
        line.fill(0);
    }

    /// Send the answer typed in its window `id` (as its view just said:
    /// `Shell::tell_text`).
    pub fn answer(&mut self, cx: &mut Cx, id: WindowId) {
        if !self.conv.ready() {
            return;
        }
        let typed = cx.take_field_text(id);
        self.clear(cx, Some(id));
        let mut r = Reply::Answer(typed);
        self.reply(&r);
        if let Reply::Answer(a) = &mut r {
            // SAFETY: zero bytes keep the string valid UTF-8.
            unsafe { a.as_bytes_mut().fill(0) };
        }
        self.conv.sent();
    }

    /// What sudo said; true once it's done.
    pub fn said(&mut self, a: Ask) -> bool {
        match a {
            Ask::Info(t) => {
                self.conv.error.clear();
                // pam_fprintd again (after a finger it didn't know) while
                // the password is asked too: ours says both.
                if self.finger_too && olo_system::fingerprint::listening(&t) {
                    self.conv.info.clear();
                    self.tell_ways();
                } else {
                    self.conv.info = t;
                }
            }
            Ask::Error(t) => {
                self.finger_error = self.finger_too && !self.conv.checking;
                self.conv.checking = false;
                self.conv.error = if t.starts_with("Sorry, try again") { olo_kit::words::tr("Sorry, that didn’t work. Please try again.").into() } else { t };
            }
            Ask::Prompt(t) => {
                // Past the fingerprint, if there was one, unless it's
                // listened for alongside.
                if !self.finger_too {
                    self.conv.info.clear();
                }
                self.conv.ask(t, false);
                self.tell_ways();
            }
            Ask::Finger(on) => {
                self.finger_too = on;
                if !on && std::mem::take(&mut self.finger_error) {
                    self.conv.error.clear();
                }
                // Ours in place of pam_fprintd's "Place your finger…".
                if on || olo_system::fingerprint::listening(&self.conv.info) {
                    self.conv.info.clear();
                }
                self.tell_ways();
            }
            Ask::Done(_) => return true,
            Ask::Begin { .. } => {}
        }
        false
    }

    /// PAM takes a fingerprint first: say so until sudo says otherwise.
    pub fn touch(&mut self) {
        self.fingerprint = true;
        self.tell_ways();
    }

    /// Wait for a touch of a security key set up (if one is plugged in),
    /// its answer coming to `proxy` as `Event::Key`.
    /// Not where nobody sits at the computer (a test session, an agent's
    /// screen): the key is the person's.
    pub fn wait_for_key(&mut self, proxy: Proxy) {
        if !olo_system::env::key_here() {
            return;
        }
        let Some(user) = olo_system::auth::current_user() else { return };
        let (conn, p) = (self.conn, proxy.clone());
        self.key = Some(olo_fido::touch(user, move || p.send(Event::KeyWaiting(conn)), move |r| proxy.send(Event::Key(conn, r.map_err(|e| e.to_string())))));
    }

    /// The key waits for a touch: say so.
    pub fn key_waiting(&mut self) {
        self.key_waiting = true;
        self.tell_ways();
    }

    /// Say how the window can be answered (a finger, a key, typing), while
    /// sudo hasn't said otherwise.
    fn tell_ways(&mut self) {
        if self.conv.checking || !(self.conv.info.is_empty() || widgets::WAYS_IN.contains(&self.conv.info.as_str())) {
            return;
        }
        let typing = self.conv.prompt.is_some();
        let finger = self.fingerprint && !typing || self.finger_too;
        self.conv.info = widgets::ways_in(finger, self.key_waiting, typing).unwrap_or_default().to_owned();
    }

    /// The security key's answer: its password goes to sudo now if sudo
    /// is asking, else when it asks; or why it didn't.
    pub fn key_said(&mut self, r: Result<Zeroizing<String>, String>, cx: &mut Cx, id: Option<WindowId>) {
        self.key_waiting = false;
        self.key = None;
        match r {
            Ok(password) => {
                self.key_password = Some(password);
                self.answer_with_key(cx, id);
            }
            Err(why) => {
                if !self.conv.checking {
                    self.conv.info = olo_kit::tr!("{} Type your password.", why);
                }
            }
        }
    }

    /// The key's password to sudo, if sudo is asking and the key gave one
    /// (once: asked again, the person types it).
    pub fn answer_with_key(&mut self, cx: &mut Cx, id: Option<WindowId>) {
        if !self.conv.ready() {
            return;
        }
        let Some(password) = self.key_password.take() else { return };
        self.clear(cx, id);
        let mut r = Reply::Answer(password.to_string());
        self.reply(&r);
        if let Reply::Answer(a) = &mut r {
            a.zeroize();
        }
        self.conv.sent();
    }
}

/// `s`, zeroed (what was typed, done with).
fn zeroized(mut s: String) -> String {
    s.zeroize();
    s
}

fn alert_body(request: &Request, field: &Child<TextField>, buttons: Element, cx: &WindowCx) -> Element {
    let p = olo_kit::theme::palette();
    let command = div()
        .w_full()
        .p(px(PAD))
        .bg(style::c(p.document_background))
        .border_1()
        .border_color(style::shade(&p, p.panel_background, 1.3))
        .font(style::mono_font(FontWeight::NORMAL))
        .text_color(style::c(p.document_text))
        .line_clamp(COMMAND_ROWS)
        .child(request.command.clone());
    widgets::AlertFrame::new(ICON)
        .child(widgets::alert::alert_title("Authentication Required"))
        .child(div().h(px(m::TIGHT)))
        .child(widgets::paragraph(request.message()))
        .child(div().h(px(m::TIGHT)))
        .child(command)
        .child(div().h(px(m::SPACING)))
        .child(ConversationField::new(cx, &request.conv, field, DIVIDER))
        .child(div().h(px(m::SPACING)).flex_shrink_0())
        .child(buttons)
        .into_element()
}

impl Terminal {
    /// sudo's password window: who asks, the command, sudo's conversation.
    pub(crate) fn render_sudo(&mut self, sh: &mut Shell, cx: &mut ShellCx) -> Element {
        let id = sh.id;
        let Some(Win::Sudo(r)) = self.windows.get(&id) else { return div() };
        let Some(field) = &sh.field else { return div() };
        let ready = r.conv.ready();
        field.update(cx, |f, cx| f.set_enabled(ready, cx));
        // (What's typed is the field's until it's sent: its view says it
        // as Authenticate is pressed, and Terminal takes it.)
        let go = cx.listener(move |sh: &mut Shell, _: &ClickEvent, cx| {
            sh.tell_text(cx);
            terminal().sudo_choice(&mut Cx, id, Choice::Authenticate);
        });
        let row = widgets::button_row()
            .child(Button::new("Cancel").on_click(on(move |t, _: &ClickEvent, _| t.sudo_choice(&mut Cx, id, Choice::Cancel))))
            .child(Button::new("Authenticate").default(true).enabled(ready).on_click(go));
        div()
            .w_full()
            .track_focus(&sh.focus)
            .on_key_down(on(move |t, e: &KeyDownEvent, w| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    w.stop_propagation();
                    t.sudo_choice(&mut Cx, id, Choice::Cancel);
                }
            }))
            .child(alert_body(r, field, row, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{
        Cx, View,
        lint::{Lint, assert_clean},
        widgets::text_field,
    };

    struct SudoAlert {
        request: Request,
        field: Child<TextField>,
    }

    impl View for SudoAlert {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let buttons = widgets::button_row().child(Button::new("Cancel")).child(Button::new("Authenticate").default(true).enabled(self.request.conv.ready()));
            alert_body(&self.request, &self.field, buttons, cx)
        }
    }

    #[test]
    fn ui_lint_long_pam_messages() {
        let mut lint = Lint::new();
        for (kind, event) in [
            ("error", Ask::Error("The authentication module could not reach the account directory. Connect to the office network and try the command again.".into())),
            ("note", Ask::Info("Use the password issued for this account. If the password has expired, update it before running the command again.".into())),
            ("prompt", Ask::Prompt("Enter your directory password to run the package update for the system software on this computer:".into())),
        ] {
            let findings = lint.window(&window_options().kit_options(), move |cx| {
                let (stream, _) = UnixStream::pair().unwrap();
                let mut request = Request::new(1, stream, &["dnf".into(), "upgrade".into()], None, Some("Updates".into()));
                request.said(Ask::Prompt("Password:".into()));
                request.said(event.clone());
                let field = text_field(cx, |f| f.name("Password").password(true));
                SudoAlert { request, field }
            });
            assert_clean(kind, &findings);
        }
    }

    /// What the window says as olo-sudo's two checks go: the finger
    /// alongside the password, its own error gone when it stops.
    #[test]
    fn the_finger_alongside_the_password() {
        let (a, _b) = UnixStream::pair().unwrap();
        let mut r = Request::new(1, a, &["true".into()], None, None);
        r.touch();
        assert_eq!(r.conv.info, widgets::WAYS_IN[3]);
        r.said(Ask::Info("Place your finger on the fingerprint reader".into()));
        r.said(Ask::Finger(true));
        assert_eq!(r.conv.info, widgets::WAYS_IN[3]);
        r.said(Ask::Prompt("Password:".into()));
        assert!(r.conv.ready());
        assert_eq!(r.conv.info, widgets::WAYS_IN[2], "the finger and typing, both");
        // A key waiting too.
        r.key_waiting();
        assert_eq!(r.conv.info, widgets::WAYS_IN[0]);
        // A finger it doesn't know: its error, then it listens again.
        r.said(Ask::Error("Failed to match fingerprint".into()));
        assert_eq!(r.conv.error, "Failed to match fingerprint");
        r.said(Ask::Info("Place your finger on the fingerprint reader".into()));
        assert_eq!(r.conv.info, widgets::WAYS_IN[0], "ours, not pam_fprintd's");
        r.said(Ask::Error("Verification timed out".into()));
        r.said(Ask::Finger(false));
        assert!(r.conv.error.is_empty(), "the finger's error goes with it");
        assert_eq!(r.conv.info, widgets::WAYS_IN[4], "the key and typing");
        // A wrong password's error stays.
        r.conv.sent();
        r.said(Ask::Error("Sorry, try again.".into()));
        r.said(Ask::Prompt("Password:".into()));
        assert_eq!(r.conv.error, "Sorry, that didn’t work. Please try again.");
    }

    #[test]
    fn ancestors_lead_to_init() {
        let me = std::process::id() as i32;
        let up = ancestors(me);
        // SAFETY: getppid can't fail.
        assert_eq!(up.first().copied(), Some(unsafe { libc::getppid() }).filter(|&p| p > 1));
        assert!(!up.contains(&me));
    }
}
