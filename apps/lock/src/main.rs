//! The lock screen. app_server starts it (on a socket of its own, so only
//! this process can lock and unlock) when the screen locks; it covers every
//! output, shows the time, and asks for the password, a fingerprint or
//! the person's face. Unlocking ends the session lock and the process.
//!
//! Not a security key (Ben, 2026-11-13: "if someone found the laptop and
//! got the login screen we can't have them just pressing the yubikey to
//! get access"): a YubiKey Nano never leaves its port, so a touch proves
//! nothing of who holds the computer. The key approves what asks once
//! someone is in (sudo, polkit, Passwords), not the way in.
//!
//! Both checks run on worker threads: PAM for the password (which sleeps on
//! a failure) and fprintd for Touch ID, listening the whole time.
//!
//! The lock itself (who is asked, what was answered) is kept on the app's
//! looper, apart from any window: each output's window is on a looper of
//! its own, is told what to show, and says what was typed. The panel
//! goes on the main display, or on the first that can be seen while the
//! main one is dark (`olo_protocol::password_displays`); if its window
//! goes (its display unplugged), the next display in that order has it.
//!
//! Remote Desktop (issue #152): while a device is connected, a line under
//! the panel on its display (`REMOTE-1`) says where from, and the lock
//! screen tells the service of each wrong password typed there, which
//! counts against the device. Only the password unlocks then: the
//! fingerprint reader and the camera are left alone until it has gone.
//! After a session, a line on the computer's own displays says when it was, until the person unlocks; unlocking at
//! the computer marks that they are back (the service's notices). Both of
//! those are the person's own session's alone: another session of theirs
//! (an Agent Screen's) shares the runtime folder, and neither shows the
//! line nor marks a return.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use olo_kit::{
    AppCx, Bounds, Child, Cx, Element, FontWeight, InteractiveElement as _, ParentElement as _, SessionLockEvent, Styled as _, View, WindowHandle, canvas, div, icons, metrics as m, point, px, size,
    style, theme,
    widgets::{TextControl, TextField, TextFieldEvent, text_field},
};
use olo_protocol::{
    passwords_link::{Link, Message, Method},
    remote_desktop as rd,
};
use olo_system::{auth, fingerprint};
use zeroize::Zeroizing;

const APP_ID: &str = "olo.lock";
const PANEL: (f32, f32) = (340.0, 160.0);
const BELOW_CENTRE: f32 = 40.0;
/// How long a wrong answer shakes the panel.
const SHAKE: f32 = 0.4;

enum Verified {
    Password(Zeroizing<String>),
    Face,
    Finger,
}

enum Msg {
    Password {
        result: Result<Zeroizing<String>, auth::Refusal>,
        /// For a password typed on a device's display: whether the same
        /// connection was still there once PAM answered.
        same_device: bool,
    },
    /// What the reader said, during the listen numbered `listen`.
    Finger { listen: u64, event: fingerprint::Event },
    /// The sensor isn't there or has no prints for this user.
    NoFinger { listen: u64 },
    /// How a look at the camera went (face unlock).
    Face(olo_system::face::Look),
    /// A screen says: a password was entered on the display named
    /// `output`.
    Submit { output: String, password: String },
    /// A screen says: the password field's text changed.
    Typed,
    /// A screen says: someone is there (a key, the pointer).
    Activity,
    /// The displays changed: a window covering one may have gone.
    Displays,
    /// app_server says which displays are in the desktop now (one
    /// switched off, or on again, keeps its window but not the panel).
    Desktop(Vec<String>),
    /// Remote Desktop as it is now, read on its thread: at the start, and
    /// whenever its state, its recent connections or the mark of the
    /// person's last return change.
    Remote(Remote),
}

/// A look at the camera at most this often (someone being there, again
/// and again, doesn't keep its light on).
const FACE_EVERY: Duration = Duration::from_secs(5);

/// A screen says someone is there at most this often while the pointer
/// moves over it.
const ACTIVITY_EVERY: Duration = Duration::from_secs(1);

#[derive(PartialEq)]
enum Status {
    Idle,
    Checking,
    Error(String),
}

/// The one lock, on the app's looper.
struct Lock {
    passwords: Option<Link>,
    worker: std::sync::mpsc::Sender<std::thread::JoinHandle<()>>,
    user: String,
    status: Status,
    /// What the fingerprint sensor last said (None: not offered).
    finger: Option<String>,
    /// The reader listening, if it was asked to (`start_fingerprint`).
    reader: Option<Reader>,
    /// The listen whose words count. Each stop moves it on, so the words
    /// of a listen stopped, a match among them, are not heard.
    listen: u64,
    /// The thread letting go of a reader that was stopped: the next listen
    /// waits for it, as fprintd lets one program claim the reader at a
    /// time.
    stopping: Option<std::thread::JoinHandle<()>>,
    /// The session is locked (`SessionLockEvent::Locked` has come).
    locked: bool,
    /// The device's display (`REMOTE-1`) is among those covered: a device
    /// is connected to this session, and only the password unlocks it.
    /// Neither the reader nor the camera is asked meanwhile, so neither the
    /// device's input (which wakes `look`) nor a finger or a face at the
    /// computer lets anyone into the session the device is using.
    device_here: bool,
    /// What the camera said, when it didn't know the face.
    face_note: Option<String>,
    /// A look going, and when the last began.
    face_looking: bool,
    face_last: Option<Instant>,
    unlocking: bool,
    /// The password being checked, or last checked, was typed on the
    /// device's display (`REMOTE-1`): the device's, not the person's at
    /// the computer.
    by_device: bool,
    /// Every output's window.
    screens: Vec<(String, WindowHandle<Screen>)>,
    /// The displays of the desktop, by connector, in the order the panel
    /// tries them (`olo_protocol::password_displays`), as app_server last
    /// said (empty until it has: every window has the panel then).
    desktop: Vec<String>,
    remote: Remote,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The fingerprint reader listening, on a thread of its own.
struct Reader {
    stop: fingerprint::Stop,
    thread: std::thread::JoinHandle<()>,
}

/// Remote Desktop, as the lock screen tells of it.
#[derive(Default)]
struct Remote {
    /// A device is connected: where from, for the line on its display.
    connected: Option<String>,
    /// That device's connection, by its number.
    id: Option<u64>,
    /// When the last session was, for the line on the computer's own
    /// displays: one that ended since the person was last here.
    was: Option<String>,
}

impl Remote {
    /// Read on a thread of its own ([`follow_remote`]): the home folder
    /// may be slow, or not there yet.
    fn read() -> Remote {
        let state = rd::State::load();
        if let Some(c) = &state.connected {
            let network = olo_kit::remote_desktop::network(&c.network);
            return Remote { connected: Some(olo_kit::remote_desktop::connected_from(&c.name, &network)), id: Some(c.id), was: None };
        }
        // (Said only in the person's own session: an Agent Screen's lock
        // screen showed the computer's last session too.)
        if !olo_xdg::session::real() {
            return Remote::default();
        }
        let seen = rd::seen_at(&rd::seen_path()).unwrap_or(0);
        let recent = rd::Recent::load();
        // (A device turned away after the password was given no screen:
        // it wasn't connected.)
        let last = recent.connections.iter().rev().find(|c| c.refused.is_none() && c.failed == 0 && !c.turned_away && c.ended.is_some_and(|e| e > seen));
        let now = unix_now();
        Remote { connected: None, id: None, was: last.map(|c| olo_kit::remote_desktop::was_connected(&c.from, c.at, c.ended.unwrap_or(c.at), now)) }
    }

    /// The line on the display named `output`.
    fn line(&self, output: &str) -> Option<String> {
        if output == rd::OUTPUT { self.connected.clone() } else { self.connected.is_none().then(|| self.was.clone()).flatten() }
    }
}

/// Remote Desktop's files followed and read on a thread of their own,
/// never on the app's: what they say comes as [`Msg::Remote`]. Changes
/// that come while one reading is under way make one more, not many.
fn follow_remote(proxy: olo_kit::Proxy) {
    let _ = std::thread::Builder::new().name("remote-desktop".into()).spawn(move || {
        let (changed, changes) = std::sync::mpsc::channel();
        // (For as long as the lock screen runs.)
        std::mem::forget(olo_kit::watch::watch([rd::State::path(), rd::Recent::path(), rd::seen_path()], move |_| {
            let _ = changed.send(());
        }));
        loop {
            proxy.send(Msg::Remote(Remote::read()));
            if changes.recv().is_err() {
                return;
            }
            while changes.try_recv().is_ok() {}
        }
    });
}

/// The device connected now, by its number.
fn connected_id() -> Option<u64> {
    rd::State::load().connected.map(|c| c.id)
}

fn clock_text() -> (String, String) {
    let now = olo_kit::clock::now();
    (now.clock(), now.date())
}

impl Lock {
    fn new(passwords: Option<Link>, worker: std::sync::mpsc::Sender<std::thread::JoinHandle<()>>, user: String) -> Lock {
        Lock {
            passwords,
            worker,
            user,
            status: Status::Idle,
            finger: None,
            reader: None,
            listen: 0,
            stopping: None,
            locked: false,
            device_here: false,
            face_note: None,
            face_looking: false,
            face_last: None,
            unlocking: false,
            by_device: false,
            screens: Vec::new(),
            desktop: Vec::new(),
            remote: Remote::default(),
        }
    }

    fn start_fingerprint(&mut self) {
        // Not in a test: `OLO_NO_FINGERPRINT`, a debug build checking
        // passwords with a private PAM service, or a session nobody sits
        // at, leaves the reader (the person's own) alone.
        if !olo_system::env::finger_here() || cfg!(debug_assertions) && std::env::var_os("OLO_PAM_CONFDIR").is_some() {
            return;
        }
        let (user, stop, proxy, listen, before) = (self.user.clone(), fingerprint::Stop::default(), olo_kit::proxy(), self.listen, self.stopping.take());
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("fingerprint".into())
            .spawn(move || {
                // (The reader let go of by the listen stopped before.)
                if let Some(before) = before {
                    let _ = before.join();
                }
                match fingerprint::enrolled(&user) {
                    Ok(true) => {}
                    Ok(false) | Err(_) => {
                        proxy.send(Msg::NoFinger { listen });
                        return;
                    }
                }
                let p = proxy.clone();
                match fingerprint::verify(&user, &s, move |event| p.send(Msg::Finger { listen, event })) {
                    Ok(_) => {}
                    Err(e) => {
                        tracing::info!("fingerprint: {e}");
                        proxy.send(Msg::NoFinger { listen });
                    }
                }
            })
            .expect("thread");
        self.reader = Some(Reader { stop, thread });
    }

    /// The reader stops listening, and what it says from now on isn't
    /// heard (`listen`). Stopping asks fprintd on the system bus, so it is
    /// done on a thread, which waits for the listen to end.
    fn stop_fingerprint(&mut self) {
        self.listen += 1;
        self.finger = None;
        let Some(Reader { stop, thread }) = self.reader.take() else { return };
        // (Marked at once: the listen ends at its next word, and fprintd
        // is told on the thread.)
        stop.stop_flag();
        let before = self.stopping.take();
        self.stopping = std::thread::Builder::new()
            .name("fingerprint stop".into())
            .spawn(move || {
                stop.stop();
                let _ = thread.join();
                if let Some(before) = before {
                    let _ = before.join();
                }
            })
            .ok();
    }

    /// The displays covered now, as the session locks (`locked`) or since
    /// (a display plugged in or gone, a device connecting or leaving).
    /// While the device's display (`REMOTE-1`) is among them, only the
    /// password unlocks: the reader is stopped, and the camera isn't
    /// asked. Both come back once the display has gone. (Told by what
    /// this lock screen covers, not by Remote Desktop's state: an Agent
    /// Screen's lock screen shares that, and its session has no device.)
    fn covered(&mut self, screens: Vec<(String, WindowHandle<Screen>)>, locked: bool) {
        self.screens = screens;
        self.locked |= locked;
        self.device_here = self.screens.iter().any(|(output, _)| output == rd::OUTPUT);
        if self.device_here {
            self.stop_fingerprint();
            self.face_note = None;
        } else if self.locked && !self.unlocking && self.reader.is_none() {
            self.start_fingerprint();
        }
        self.tell_screens();
    }

    /// Someone is there (a key, the pointer): the camera looks (not more
    /// often than `FACE_EVERY`).
    fn activity(&mut self) {
        self.look();
    }

    /// Look for this user's face (olo-faced), on a thread.
    fn look(&mut self) {
        if self.face_looking || self.unlocking || self.device_here || self.face_last.is_some_and(|t| t.elapsed() < FACE_EVERY) || !olo_system::env::face_here() {
            return;
        }
        self.face_looking = true;
        self.face_last = Some(Instant::now());
        let proxy = olo_kit::proxy();
        std::thread::Builder::new().name("face".into()).spawn(move || proxy.send(Msg::Face(olo_system::face::verify(3000)))).expect("thread");
    }

    /// Check `password` through PAM, on a thread. A wrong one counts
    /// against `device`, the connection it was typed on, and only if that
    /// connection is still there once PAM has answered: one that took its
    /// place meanwhile didn't type it, and nobody is charged. (A refusal
    /// of the account or a lockout isn't a wrong password.) A right one
    /// typed on a device's display (`by_device`) unlocks only if that
    /// connection is still there once PAM has answered.
    fn check(&mut self, password: String, by_device: bool, device: Option<u64>) {
        self.status = Status::Checking;
        let (user, proxy) = (self.user.clone(), olo_kit::proxy());
        std::thread::Builder::new()
            .name("pam".into())
            .spawn(move || {
                let password = Zeroizing::new(password);
                let device = if by_device { device.or_else(connected_id) } else { None };
                let result = auth::try_password(&user, &password).map(|()| password);
                let current = if by_device { connected_id() } else { None };
                if let (Err(refused), Some(id)) = (&result, device)
                    && refused.wrong_password
                    && current == Some(id)
                    && let Err(e) = rd::tell_wrong_at_lock(&rd::lock_wrong_path(), id)
                {
                    tracing::warn!("Remote Desktop's count of wrong passwords: {e}");
                }
                let same_device = !by_device || (device.is_some() && current == device);
                proxy.send(Msg::Password { result, same_device });
            })
            .expect("thread");
    }

    fn unlock(&mut self, verified: Verified) {
        if self.unlocking {
            return;
        }
        self.unlocking = true;
        if let Some(reader) = &self.reader {
            reader.stop.stop();
        }
        // Who unlocked, as it happened: a password typed on the device's
        // display is the device's; one typed at the computer, a finger or
        // a face, the person's. (When the thread below decided it from who
        // was connected by then, a device that unlocked and left meanwhile
        // was taken for the person, and the person for a device that
        // connected meanwhile.)
        let back = !(matches!(verified, Verified::Password(_)) && self.by_device);
        // (app_server has heard by the time this returns.)
        olo_kit::unlock_session();
        // The person is back at the computer: the service tells them what
        // came while they were away (Remote Desktop turned off since, too).
        // Only in their own session, and nothing where Remote Desktop was
        // never used. On a thread: the program waits for it as it ends.
        let now = unix_now();
        if back
            && let Ok(mark) = std::thread::Builder::new().name("remote-desktop seen".into()).spawn(move || {
                if olo_xdg::session::real()
                    && rd::kept_dir().is_dir()
                    && let Err(e) = rd::mark_seen(&rd::seen_path(), now)
                {
                    tracing::warn!("Remote Desktop's mark: {e}");
                }
            })
        {
            let _ = self.worker.send(mark);
        }
        if let Some(link) = self.passwords.take()
            && let Ok(Message::State(cycle, _)) = link.receive()
        {
            match verified {
                Verified::Password(password) => {
                    // The desktop is visible again. Derive on a worker,
                    // keeping this locker's connection to the server.
                    if let Ok(worker) = std::thread::Builder::new().name("passwords key".into()).spawn(move || {
                        if let Ok(salt) = olo_login_key::vault_salt(&olo_xdg::config_dir().join("passwords.vault")) {
                            let key = olo_login_key::vault_key(password.as_bytes(), salt);
                            drop(password);
                            let _ = link.send(Message::Screen(cycle, Method::Password(key)));
                        }
                    }) {
                        let _ = self.worker.send(worker);
                    }
                }
                Verified::Face => {
                    let _ = link.send(Message::Screen(cycle, Method::Face));
                }
                Verified::Finger => {
                    let _ = link.send(Message::Screen(cycle, Method::Finger));
                }
            }
        }
        olo_kit::quit();
    }

    /// A wrong answer: the panel shakes, where it is.
    fn shake(&self) {
        for (i, (_, screen)) in self.screens.iter().enumerate() {
            if self.has_panel(i) && screen.is_open() {
                screen.messenger().send(ScreenMsg::Shake);
            }
        }
    }

    /// Show the panel on the first visible display with a window, or
    /// everywhere until app_server tells us which displays are visible.
    /// Older servers can give two outputs the same name. Either can
    /// have the keyboard, so both need the field.
    fn has_panel(&self, i: usize) -> bool {
        self.desktop.iter().find(|name| self.screens.iter().any(|(output, _)| output == *name)).is_none_or(|name| self.screens[i].0 == *name)
    }

    fn message(&mut self, msg: Msg) {
        match msg {
            Msg::Password { result: Ok(password), same_device } => {
                // Unlock only if who typed the password is still who is
                // here: a device that came, went, or changed while PAM was
                // checking drops the answer and asks again.
                if self.by_device == self.device_here && same_device {
                    self.unlock(Verified::Password(password));
                } else {
                    drop(password);
                    self.status = Status::Idle;
                }
            }
            Msg::Password { result: Err(refused), same_device } => {
                if self.by_device != self.device_here || !same_device {
                    self.status = Status::Idle;
                } else {
                    // (An account that has expired or is locked refuses the
                    // right password too. PAM or a notice says which.)
                    let refusal = if refused.wrong_password { olo_kit::tr!("Incorrect password") } else { olo_kit::tr!("Can’t unlock") };
                    self.status = Status::Error(match refused.error {
                        auth::AuthError::Unavailable(m) => olo_kit::tr!("Can’t check passwords ({})", m),
                        auth::AuthError::Denied(why) if !refused.wrong_password => format!("{refusal}\n{why}"),
                        // (A module's error alone; its notices under the
                        // refusal.)
                        error => error.shown(refusal),
                    });
                    // (Not for an account refused, or PAM unusable: the
                    // password may well be right.)
                    if refused.wrong_password {
                        self.shake();
                    }
                }
            }
            // (A listen stopped, as a device connected: not heard, a match
            // already on its way too.)
            Msg::Finger { listen, .. } | Msg::NoFinger { listen } if listen != self.listen => {}
            Msg::Finger { event: fingerprint::Event::Match, .. } => self.unlock(Verified::Finger),
            Msg::Finger { event: fingerprint::Event::Ready { swipe }, .. } => {
                let hint = if swipe { olo_kit::tr!("Swipe your finger or enter your password") } else { olo_kit::tr!("Touch ID or enter your password") };
                self.finger = Some(hint.into());
            }
            Msg::Finger { event: fingerprint::Event::Retry(s), .. } => self.finger = Some(s),
            Msg::Finger { event: fingerprint::Event::NoMatch, .. } => {
                self.finger = Some(olo_kit::tr!("Fingerprint not recognised").into());
                self.shake();
            }
            Msg::Finger { event: fingerprint::Event::Failed(_), .. } | Msg::NoFinger { .. } => self.finger = None,
            Msg::Face(look) => {
                self.face_looking = false;
                match look {
                    // (A look begun before the device connected.)
                    _ if self.device_here => {}
                    olo_system::face::Look::Match => self.unlock(Verified::Face),
                    olo_system::face::Look::NotYou => self.face_note = Some(olo_kit::tr!("Your face wasn’t recognised.").into()),
                    _ => {}
                }
            }
            Msg::Submit { output, password } => {
                self.activity();
                if self.status == Status::Checking || password.is_empty() {
                    let mut password = password;
                    // SAFETY: zero bytes keep the string valid UTF-8.
                    unsafe { password.as_bytes_mut().fill(0) };
                } else {
                    // Typed on the device's display (`REMOTE-1`, which only
                    // the lock screen of the session the device is in
                    // covers): the device's, with its connection as last
                    // read. Typed on another display, nobody's but the
                    // person's at the computer.
                    self.by_device = output == rd::OUTPUT;
                    let device = self.remote.id.filter(|_| self.by_device);
                    self.check(password, self.by_device, device);
                }
            }
            Msg::Typed => {
                self.activity();
                if matches!(self.status, Status::Error(_)) {
                    self.status = Status::Idle;
                }
            }
            Msg::Activity => self.activity(),
            Msg::Displays => {}
            Msg::Desktop(names) => self.desktop = names,
            Msg::Remote(remote) => self.remote = remote,
        }
        self.tell_screens();
    }

    /// What shows under the field.
    fn note(&self) -> (String, bool) {
        match &self.status {
            Status::Checking => (olo_kit::tr!("Checking…").to_owned(), false),
            Status::Error(e) => (e.clone(), true),
            Status::Idle => (
                match (&self.finger, &self.face_note) {
                    (Some(f), _) => f.clone(),
                    (None, Some(k)) => k.clone(),
                    (None, None) => olo_kit::tr!("Enter your password").to_owned(),
                },
                false,
            ),
        }
    }

    /// Every screen is told what it shows now: the panel (with the note,
    /// and whether a password can be entered) where `has_panel` says,
    /// the others none. (Not on a display switched off in Preferences ▸
    /// Display, nor a mirror: its window is there, but nobody sees it.)
    fn tell_screens(&mut self) {
        if self.unlocking {
            return;
        }
        self.screens.retain(|(_, screen)| screen.is_open());
        let (note, error) = self.note();
        let checking = self.status == Status::Checking;
        for (i, (output, screen)) in self.screens.iter().enumerate() {
            let line = self.remote.line(output);
            screen.messenger().send(ScreenMsg::Shown(Shown { panel: self.has_panel(i), note: note.clone(), error, checking, line }));
        }
    }
}

/// What a screen shows of the lock.
#[derive(Clone, Default, PartialEq)]
struct Shown {
    /// It has the panel asking for the password.
    panel: bool,
    note: String,
    error: bool,
    /// A password is being checked: none can be entered.
    checking: bool,
    /// Remote Desktop's line under the panel.
    line: Option<String>,
}

enum ScreenMsg {
    Shown(Shown),
    /// A wrong answer just came (the panel shakes).
    Shake,
    /// The minute changed.
    Minute,
    /// The next frame of the panel's shake.
    Frame,
}

/// One output's window: the desktop's colour dimmed, the time, and on
/// the main display the panel asking for the password.
struct Screen {
    user: String,
    name: String,
    /// The display it covers, by connector.
    output: String,
    /// The first workspace's desktop colour (as the settings had it).
    desktop: [u8; 3],
    field: Child<TextField>,
    shown: Shown,
    shake: Option<Instant>,
    /// When it last said someone is there.
    told: Cell<Option<Instant>>,
}

impl Screen {
    fn new(user: String, name: String, output: String, desktop: [u8; 3], cx: &mut Cx<Self>) -> Screen {
        let field = text_field(cx, |f| f.name("Password").password(true).hint("Password"));
        cx.subscribe(&field, |screen: &mut Screen, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => screen.submit(cx),
            TextFieldEvent::Changed => olo_kit::proxy().send(Msg::Typed),
            _ => olo_kit::proxy().send(Msg::Activity),
        });
        // The clock ticks on the minute.
        cx.after(olo_kit::clock::to_next_minute(), ScreenMsg::Minute);
        Screen { user, name, output, desktop, field, shown: Shown::default(), shake: None, told: Cell::new(None) }
    }

    /// The password entered goes to the lock, and leaves the field.
    fn submit(&mut self, cx: &mut Cx<Self>) {
        if self.shown.checking || self.field.read(cx).text().is_empty() {
            return;
        }
        let password = self.field.read(cx).text().to_owned();
        self.field.update(cx, |f, cx| {
            f.clear_secret(cx);
            f.set_enabled(false, cx);
        });
        self.shown.checking = true;
        olo_kit::proxy().send(Msg::Submit { output: self.output.clone(), password });
        cx.invalidate();
    }
}

impl View for Screen {
    type Message = ScreenMsg;

    fn message(&mut self, message: ScreenMsg, cx: &mut Cx<Self>) {
        match message {
            ScreenMsg::Shown(shown) => {
                if shown == self.shown {
                    return;
                }
                let enabled = !shown.checking;
                self.shown = shown;
                if self.field.read(cx).enabled() != enabled {
                    self.field.update(cx, |f, cx| f.set_enabled(enabled, cx));
                }
            }
            ScreenMsg::Shake => self.shake = Some(Instant::now()),
            ScreenMsg::Minute => cx.after(olo_kit::clock::to_next_minute(), ScreenMsg::Minute),
            ScreenMsg::Frame => {}
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let [r, g, b] = self.desktop;
        let (time, date) = clock_text();
        let backdrop = canvas({
            let (time, date) = (time.clone(), date.clone());
            move |g2, bounds| {
                let p = theme::palette();
                // The desktop colour under the look's scrim: the screen is
                // clearly locked but still the person's.
                let dimmed = olo_theme::mix([r, g, b, 255], [p.scrim[0], p.scrim[1], p.scrim[2], 255], 0.55);
                style::fill_rect(g2, bounds, style::c(dimmed));
                let ink = style::c(p.desktop_text);
                let x = bounds.center().x;
                let y = bounds.top() + bounds.size.height * 0.22;
                style::label(g2, x, y, style::Align::Center, time.clone(), 72.0, style::ui_font(FontWeight::BOLD), ink);
                style::label(g2, x, y + px(56.0), style::Align::Center, date.clone(), 20.0, style::ui_font(FontWeight::BOLD), ink);
            }
        })
        .paint_key(style::key((&time, &date, self.desktop)))
        .absolute()
        .inset_0();
        // Someone there: the camera looks again.
        let mut root = div().relative().size_full().child(backdrop).on_mouse_move(cx.listener(|screen: &mut Screen, _, _| {
            if screen.told.get().is_none_or(|at| at.elapsed() >= ACTIVITY_EVERY) {
                screen.told.set(Some(Instant::now()));
                olo_kit::proxy().send(Msg::Activity);
            }
        }));
        if self.shown.panel {
            root = root.child(self.panel(cx));
            // Typing always lands in the password.
            if self.field.read(cx).enabled() && !self.field.is_focused(cx) {
                self.field.focus(cx);
            }
        }
        root
    }
}

impl Screen {
    /// The panel: the person's picture and name, the field, the note;
    /// shaken for a moment after a wrong answer, as macOS does.
    fn panel(&mut self, cx: &mut Cx<Self>) -> Element {
        let mut dx = 0.0;
        if let Some(t) = self.shake {
            let e = t.elapsed().as_secs_f32();
            if e < SHAKE {
                dx = (e * 50.0).sin() * 10.0 * (1.0 - e / SHAKE);
                // (The next frame moves it on.)
                let me = cx.view_ref();
                cx.on_next_frame(move |cx| me.send(cx, ScreenMsg::Frame));
            } else {
                self.shake = None;
            }
        }
        let (name, user) = (self.name.clone(), self.user.clone());
        let (note, error) = (self.shown.note.clone(), self.shown.error);
        let inset = m::WINDOW_INSET;
        let key = style::key((&name, &user));
        let face = canvas(move |g, b| {
            let p = theme::palette();
            let outer = Bounds::from_corners(b.origin - point(px(1.0), px(1.0)), b.bottom_right() + point(px(1.0), px(1.0)));
            style::fill_rect(g, outer, style::c(p.frame_focused[0]));
            style::fill_rect(g, b, style::c(p.panel_background));
            style::raised(g, b, &p);
            let icon = Bounds { origin: b.origin + point(px(inset), px(inset)), size: size(px(64.0), px(64.0)) };
            icons::paint(g, icon, "people");
            let text_x = icon.right() + px(inset);
            let ink = style::c(p.panel_text);
            style::label(g, text_x, icon.top() + px(16.0), style::Align::Left, name.clone(), 16.0, style::ui_font(FontWeight::BOLD), ink);
            let mut y = icon.top() + px(38.0);
            if name != user {
                style::label(g, text_x, y, style::Align::Left, user.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::disabled_text(&p));
                y += px(18.0);
            }
            style::label(g, text_x, y, style::Align::Left, olo_kit::tr!("This computer is locked."), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink);
        })
        .paint_key(key)
        .absolute()
        .inset_0();
        let field = div().absolute().left(px(inset)).right(px(inset)).top(px(inset + 64.0 + inset)).h(px(m::CONTROL_HEIGHT)).child(TextControl::new(cx, &self.field));
        // Grow down from the field, leaving a margin at the screen edge.
        let p = theme::palette();
        let color = if error { style::c(p.failure) } else { style::disabled_text(&p) };
        let remote = self.shown.line.clone();
        let below = if remote.is_some() { olo_kit::REMOTE_LINE_GAP + olo_kit::REMOTE_LINE_HEIGHT } else { 0.0 };
        let room = (f32::from(cx.viewport_size().height) - PANEL.1) / 2.0 - BELOW_CENTRE - inset - below;
        let note = olo_kit::PanelNote::new(note, PANEL.0 - 2.0 * inset, room);
        let more = note.growth();
        let note = note.paragraph(inset, inset + 64.0 + inset + m::CONTROL_HEIGHT + inset + 4.0, color);
        let panel = div().relative().left(px(dx)).w(px(PANEL.0)).h(px(PANEL.1 + more)).child(face).child(field).child(note).id("panel");
        // Centred, a little below the middle (grown downwards only: the
        // date and time above it stay clear), Remote Desktop's line under
        // it (which doesn't shake).
        let mut holder = div().relative().top(px(BELOW_CENTRE + more / 2.0)).w(px(PANEL.0)).h(px(PANEL.1 + more)).child(panel);
        if let Some(text) = remote {
            let top = PANEL.1 + more + olo_kit::REMOTE_LINE_GAP;
            holder = holder.child(div().absolute().left(px(-PANEL.0 / 2.0)).w(px(PANEL.0 * 2.0)).top(px(top)).h(px(olo_kit::REMOTE_LINE_HEIGHT)).child(olo_kit::remote_line(text.into())));
        }
        div().absolute().inset_0().flex().items_center().justify_center().child(holder)
    }
}

fn main() {
    olo_crash::install();
    // SAFETY: take the launcher's socket immediately, before threads can
    // read the environment or a child can inherit the descriptor.
    let passwords = unsafe { Link::inherited("olo-app-server") };
    let (worker, finished) = std::sync::mpsc::channel();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    olo_kit::run(APP_ID, |app: &mut AppCx| {
        let user = auth::current_user().unwrap_or_else(|| "user".into());
        let name = auth::full_name(&user).unwrap_or_else(|| user.clone());
        let desktop = olo_kit::settings::current().unwrap_or_default().workspace_color(0);
        let lock = Rc::new(RefCell::new(Lock::new(passwords, worker, user.clone())));
        let l = lock.clone();
        olo_kit::message_handler(app, move |m, _| {
            if let Ok(m) = m.downcast::<Msg>() {
                l.borrow_mut().message(*m);
            }
        });
        // (A display unplugged: its window goes, and the panel with it
        // if it had it. The next screen has it then.)
        let proxy = olo_kit::proxy();
        olo_kit::on_displays_changed(move || proxy.send(Msg::Displays));
        // Which display has the panel: app_server's displays, the main one
        // first and dark ones last.
        let proxy = olo_kit::proxy();
        olo_kit::watch_password_displays(move |names| proxy.send(Msg::Desktop(names)));
        // Remote Desktop: a device connecting or going, a session ending.
        follow_remote(olo_kit::proxy());
        let events = lock.clone();
        let locked = olo_kit::lock_session(
            app,
            move |output, cx| Screen::new(user.clone(), name.clone(), output.to_owned(), desktop, cx),
            move |event, screens, _| match event {
                SessionLockEvent::Locked | SessionLockEvent::Outputs => events.borrow_mut().covered(screens.to_vec(), event == SessionLockEvent::Locked),
                // Refused (another lock screen?) or ended: nothing to do.
                SessionLockEvent::Finished => olo_kit::quit(),
            },
        );
        if let Err(e) = locked {
            eprintln!("olo-lock: {e}");
            olo_kit::quit();
        }
    });
    // The UI is gone. Let the single winning check finish delivery, and
    // Remote Desktop's mark be written.
    while let Ok(thread) = finished.try_recv() {
        let _ = thread.join();
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

#[test]
fn a_long_refusal_stays_on_the_smallest_screen() {
    test_language::in_language("en", || {
        let mut lint = olo_kit::lint::Lint::new();
        let options = olo_kit::WindowOptions::new("Lock", 1280.0, 800.0);
        for word in ["W", "界"] {
            let detail = [word.repeat(200), word.repeat(200), word.repeat(200), format!("{} Retry in 8 minutes.", word.repeat(180))].join(" ");
            let note = auth::AuthError::Told(auth::Said::Notice, detail).shown("Incorrect password");
            let told = note.clone();
            let nodes = lint.tree_after(
                &options,
                |cx| Screen::new("sam".into(), "Sam".into(), "DSI-1".into(), [0; 3], cx),
                move |screen, cx| screen.message(ScreenMsg::Shown(Shown { panel: true, note: told, error: true, checking: false, line: None }), cx),
            );
            // (An agent reads all of it, with what isn't shown.)
            let label = nodes.iter().find(|n| n.name.as_deref() == Some(&note)).expect("the refusal, whole");
            assert!(label.y + label.height < 800.0, "refusal ends at {}", label.y + label.height);
        }
    });
}

#[test]
fn a_password_error_takes_precedence_over_the_reader_hint_until_typing() {
    olo_kit::words::set("ja");
    let mut lock = Lock::new(None, std::sync::mpsc::channel().0, "sam".into());
    lock.face_looking = true; // Typing cannot start a camera check in this test.
    lock.message(Msg::Finger { listen: 0, event: fingerprint::Event::Ready { swipe: true } });
    lock.message(Msg::Password { result: Err(auth::Refusal { error: auth::AuthError::Unavailable("EIO".into()), wrong_password: false }), same_device: true });
    assert_eq!(lock.note(), ("パスワードを確認できません（EIO）".into(), true));
    lock.message(Msg::Typed);
    assert_eq!(lock.note(), ("指をスライドするか、パスワードを入力してください".into(), false));
}

/// Someone who had typed the right password was told "Incorrect password"
/// where PAM refused their account: one that has expired, or one locked
/// after too many wrong passwords, which a notice says. A notice that came
/// before a wrong password is under the refusal, and a module's own error is
/// shown alone, as before.
#[test]
fn only_a_wrong_password_is_called_one() {
    test_language::in_language("en", || {
        let expired = "User account has expired";
        let locked = "The account is locked due to 3 failed logins. (10 minutes left to unlock)";
        let touch = "Touch your security key";
        for (error, wrong_password, says) in [
            (auth::AuthError::Denied("Authentication failure".into()), true, "Incorrect password".to_owned()),
            (auth::AuthError::Denied(expired.into()), false, format!("Can’t unlock\n{expired}")),
            (auth::AuthError::Told(auth::Said::Error, expired.into()), false, expired.to_owned()),
            (auth::AuthError::Told(auth::Said::Error, expired.into()), true, expired.to_owned()),
            (auth::AuthError::Told(auth::Said::Notice, locked.into()), false, format!("Can’t unlock\n{locked}")),
            (auth::AuthError::Told(auth::Said::Notice, touch.into()), true, format!("Incorrect password\n{touch}")),
        ] {
            let mut lock = Lock::new(None, std::sync::mpsc::channel().0, "sam".into());
            lock.message(Msg::Password { result: Err(auth::Refusal { error, wrong_password }), same_device: true });
            assert_eq!(lock.note(), (says, true));
        }
    });
}

/// Remote Desktop's side of the lock screen, each test in a program of
/// its own: the lock as `main` makes it, a runtime and a state folder of
/// the test's own (Remote Desktop used here: its kept folder is there),
/// and a private PAM stack that asks for the password and knows
/// [`RIGHT`](remote_tests::RIGHT). The service is the files it reads.
#[cfg(test)]
mod remote_tests {
    use super::*;
    use std::{path::PathBuf, sync::mpsc, thread::JoinHandle};

    const HANG_GUARD: Duration = Duration::from_secs(75);
    pub(super) const RIGHT: &str = "open sesame";
    /// One of the computer's own displays.
    const PANEL: &str = "DSI-1";

    /// What a test runs on the app's looper, with the lock.
    type Probe = Box<dyn FnOnce(&mut Lock) + Send>;

    struct Rig {
        /// Each password's answer: let in or not.
        answers: mpsc::Receiver<bool>,
        /// Each time the lock reached for fprintd's bus, and for the face
        /// service's (the test's stand-ins, `readers`).
        fprint: mpsc::Receiver<()>,
        face: mpsc::Receiver<()>,
        /// The threads the lock leaves the program to wait for.
        worker: mpsc::Receiver<JoinHandle<()>>,
        ended: mpsc::Receiver<()>,
    }

    /// The test's folder, removed once its program has ended, passed or
    /// not.
    struct Gone(PathBuf);

    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Runs `test` (`remote_tests::NAME`) in a program of its own, the
    /// person's own session there or another of theirs (`real`). Here,
    /// once it has passed there, None; there, the lock. With `readers`,
    /// fprintd's bus and the face service's are the test's own, and no
    /// password is checked (a private PAM service keeps the reader off).
    fn in_own_program(test: &str, real: bool, readers: bool) -> Option<Rig> {
        let dir = PathBuf::from(format!("/var/tmp/olo-lock-{}-{}", test.rsplit("::").next().unwrap(), std::process::id()));
        let mut gone = None;
        let ran = olo_kit::lint::own_program_with(test, |child| {
            gone = Some(Gone(dir.clone()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("state/olo/remote-desktop")).unwrap();
            std::fs::create_dir_all(dir.join("pam")).unwrap();
            let check = dir.join("check.sh");
            std::fs::write(
                &check,
                format!("#!/bin/sh\nread -r p\nif [ -f \"{0}/hold\" ]; then\n  : > \"{0}/in-pam\"\n  while [ -f \"{0}/hold\" ]; do sleep 0.01; done\nfi\n[ \"$p\" = \"{RIGHT}\" ]\n", dir.display()),
            )
            .unwrap();
            std::fs::set_permissions(&check, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            // (A wrong password is PAM_AUTH_ERR, as pam_unix's.)
            let stack = format!("auth [success=done default=ignore] pam_exec.so expose_authtok quiet {}\nauth required pam_deny.so\naccount required pam_permit.so\n", check.display());
            std::fs::write(dir.join("pam/lock"), stack).unwrap();
            child
                .env("XDG_RUNTIME_DIR", &dir)
                .env("XDG_STATE_HOME", dir.join("state"))
                .env("OLO_LANGUAGE", "en")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("OLO_SOCKET")
                .env_remove("OLO_REAL_SESSION")
                .env_remove("OLO_PAM_CONFDIR")
                .env_remove("OLO_FPRINT_BUS")
                .env_remove("OLO_FACE_BUS");
            if readers {
                child.env("OLO_FPRINT_BUS", format!("unix:path={}", dir.join("fprint").display())).env("OLO_FACE_BUS", format!("unix:path={}", dir.join("face").display()));
            } else {
                child.env("OLO_PAM_CONFDIR", dir.join("pam")).env("OLO_PAM_SERVICE", "lock");
            }
            if real {
                child.env("OLO_REAL_SESSION", "1");
            }
        });
        if ran.is_some() {
            drop(gone);
            return None;
        }
        let (told, answers) = mpsc::channel();
        let (worker, waited) = mpsc::channel();
        // The stand-ins hear each connection and hang up: the lock's
        // thread hears that nobody is there.
        let stand_in = |name: &str| {
            let (heard, hears) = mpsc::channel();
            if readers {
                let run = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
                let listener = std::os::unix::net::UnixListener::bind(run.join(name)).unwrap();
                std::thread::spawn(move || {
                    for stream in listener.incoming() {
                        drop(stream);
                        if heard.send(()).is_err() {
                            return;
                        }
                    }
                });
            }
            hears
        };
        let (fprint, face) = (stand_in("fprint"), stand_in("face"));
        let ended = olo_kit::lint::program_that_ends(move |app| {
            let mut lock = Lock::new(None, worker, auth::current_user().unwrap_or_else(|| "sam".into()));
            // (No camera, unless the test has a stand-in for its service.)
            lock.face_looking = !readers;
            olo_kit::message_handler(app, move |m, _| match m.downcast::<Probe>() {
                Ok(probe) => probe(&mut lock),
                Err(m) => {
                    if let Ok(m) = m.downcast::<Msg>() {
                        let answer = match &*m {
                            Msg::Password { result, .. } => Some(result.is_ok()),
                            _ => None,
                        };
                        lock.message(*m);
                        if let Some(answer) = answer {
                            let _ = told.send(answer);
                        }
                    }
                }
            });
        });
        Some(Rig { answers, fprint, face, worker: waited, ended })
    }

    impl Rig {
        /// The lock reads Remote Desktop as its thread does.
        fn reads(&self) {
            self.with(|lock| lock.remote = Remote::read());
        }

        fn with<R: Send + 'static>(&self, f: impl FnOnce(&mut Lock) -> R + Send + 'static) -> R {
            let (tx, rx) = mpsc::channel();
            olo_kit::proxy().send(Box::new(move |lock: &mut Lock| _ = tx.send(f(lock))) as Probe);
            rx.recv_timeout(HANG_GUARD).expect("the lock didn't answer")
        }

        /// The lock screen covers `outputs` now (the session locking, if
        /// `locked`), each with a window of its own, as `main` hears it.
        fn covers(&self, outputs: &[&str], locked: bool) {
            let outputs: Vec<String> = outputs.iter().map(|o| o.to_string()).collect();
            self.with(move |lock| {
                let screens = outputs
                    .into_iter()
                    .map(|output| match lock.screens.iter().find(|(o, _)| *o == output) {
                        Some(kept) => kept.clone(),
                        None => {
                            let (user, name) = (lock.user.clone(), output.clone());
                            (output, olo_kit::open_window(olo_kit::WindowOptions::new("Locked", 640.0, 400.0), move |cx| Screen::new(user.clone(), user, name, [0; 3], cx)))
                        }
                    })
                    .collect();
                lock.covered(screens, locked);
            });
        }

        /// `password` typed on the display `output`: whether PAM let it in.
        fn typed(&self, output: &str, password: &str) -> bool {
            olo_kit::proxy().send(Msg::Submit { output: output.into(), password: password.into() });
            self.answers.recv_timeout(HANG_GUARD).expect("no answer to the password")
        }

        /// The lock has unlocked and the program ended: what it left to
        /// finish, finished.
        fn unlocked(&self) {
            self.ended.recv_timeout(HANG_GUARD).expect("the lock didn't end");
            while let Ok(thread) = self.worker.try_recv() {
                thread.join().unwrap();
            }
        }
    }

    /// The service says connection `id` is there (or none is).
    fn connected(id: Option<u64>) {
        let connected = id.map(|id| rd::Connected {
            id,
            name: format!("device-{id}"),
            address: "100.64.0.7".into(),
            network: rd::Network::Tailscale,
            since: unix_now(),
            speakers_silent: false,
            takes_sound: true,
        });
        rd::State { pid: std::process::id(), connected, ..rd::State::default() }.save_to(&rd::State::path()).unwrap();
    }

    /// The connections each wrong password was counted against, as the
    /// service reads them.
    fn counted() -> String {
        std::fs::read_to_string(rd::lock_wrong_path()).unwrap_or_default()
    }

    // A wrong password counts against the connection on whose display it
    // was typed, and only while that connection is still there. Typed at
    // the computer (another session of the person's, which shares the
    // runtime folder, or the computer's own display), it was charged to
    // the device connected to the person's session; typed by a device
    // that another took the place of before PAM answered, it was charged
    // to the newcomer. A device that unlocks and leaves straight away
    // marks no return of the person's.
    #[test]
    fn a_wrong_password_counts_against_the_connection_it_was_typed_on() {
        let Some(rig) = in_own_program("remote_tests::a_wrong_password_counts_against_the_connection_it_was_typed_on", true, false) else { return };
        connected(Some(7));
        rig.reads();
        assert!(!rig.typed(PANEL, "wrong"));
        assert_eq!(counted(), "", "typed at the computer");
        assert!(!rig.typed(rd::OUTPUT, "wrong"));
        assert_eq!(counted(), "7\n");
        // (Another device in its place, which the lock hasn't read yet.)
        connected(Some(8));
        assert!(!rig.typed(rd::OUTPUT, "wrong"));
        assert_eq!(counted(), "7\n", "a password the lock can't tell the typist of");

        rig.reads();
        rig.covers(&[PANEL, rd::OUTPUT], true);
        assert!(rig.typed(rd::OUTPUT, RIGHT));
        rig.unlocked();
        assert_eq!(rd::seen_at(&rd::seen_path()), None, "the device's unlock taken for the person's return");
    }

    // A password checked while a device connects, leaves, or is replaced
    // must not unlock the session for whoever is there afterwards.
    #[test]
    fn a_password_checked_while_a_device_comes_or_goes_unlocks_nothing() {
        let Some(rig) = in_own_program("remote_tests::a_password_checked_while_a_device_comes_or_goes_unlocks_nothing", true, false) else { return };
        let run = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        let (hold, in_pam) = (run.join("hold"), run.join("in-pam"));
        let wait_pam = || {
            let start = Instant::now();
            while !in_pam.exists() {
                assert!(start.elapsed() < HANG_GUARD, "PAM script never started");
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = std::fs::remove_file(&in_pam);
        };

        // 1. Device submits the right password on REMOTE-1, then leaves
        // before PAM answers: computer stays locked.
        connected(Some(7));
        rig.reads();
        rig.covers(&[PANEL, rd::OUTPUT], true);
        std::fs::write(&hold, b"").unwrap();
        olo_kit::proxy().send(Msg::Submit { output: rd::OUTPUT.into(), password: RIGHT.into() });
        wait_pam();
        rig.covers(&[PANEL], false);
        std::fs::remove_file(&hold).unwrap();
        assert!(rig.answers.recv_timeout(HANG_GUARD).expect("no PAM answer"));
        assert!(!rig.with(|lock| lock.unlocking), "unlocked after REMOTE-1 left");
        assert_eq!(rig.with(|lock| lock.note()), ("Enter your password".to_owned(), false));

        // 2. Device submits the right password on REMOTE-1, then another
        // device replaces it while REMOTE-1 stays covered: stays locked.
        connected(Some(7));
        rig.reads();
        rig.covers(&[PANEL, rd::OUTPUT], false);
        std::fs::write(&hold, b"").unwrap();
        olo_kit::proxy().send(Msg::Submit { output: rd::OUTPUT.into(), password: RIGHT.into() });
        wait_pam();
        connected(Some(8));
        std::fs::remove_file(&hold).unwrap();
        assert!(rig.answers.recv_timeout(HANG_GUARD).expect("no PAM answer"));
        assert!(!rig.with(|lock| lock.unlocking), "unlocked for a replacement device");
        assert_eq!(rig.with(|lock| lock.note()), ("Enter your password".to_owned(), false));

        // 3. Person submits the right password at the computer, then a
        // device connects before PAM answers: stays locked.
        connected(None);
        rig.reads();
        rig.covers(&[PANEL], false);
        std::fs::write(&hold, b"").unwrap();
        olo_kit::proxy().send(Msg::Submit { output: PANEL.into(), password: RIGHT.into() });
        wait_pam();
        rig.covers(&[PANEL, rd::OUTPUT], false);
        std::fs::remove_file(&hold).unwrap();
        assert!(rig.answers.recv_timeout(HANG_GUARD).expect("no PAM answer"));
        assert!(!rig.with(|lock| lock.unlocking), "unlocked for a device that arrived mid-check");
        assert_eq!(rig.with(|lock| lock.note()), ("Enter your password".to_owned(), false));

        rig.with(|_| olo_kit::quit());
        rig.ended.recv_timeout(HANG_GUARD).expect("the lock didn't end");
    }

    // Unlocked at the computer, the person is back, whoever has connected
    // since. A device that connected after the unlock kept the mark from
    // being made, and the notices came again.
    #[test]
    fn unlocking_at_the_computer_marks_the_return() {
        let Some(rig) = in_own_program("remote_tests::unlocking_at_the_computer_marks_the_return", true, false) else { return };
        // A device that passed the password and was turned away (the one
        // before it didn't give the computer back) never reached the
        // session: no line says it was connected. It said so.
        let away = rd::Connection {
            id: 8,
            at: unix_now() - 120,
            from: "sam-macbook".into(),
            address: "100.64.0.7".into(),
            network: rd::Network::Tailscale,
            ended: Some(unix_now() - 60),
            refused: None,
            did_not_sign_in: true,
            turned_away: true,
            failed: 0,
        };
        rd::Recent { connections: vec![away] }.save_to(&rd::Recent::path()).unwrap();
        rig.reads();
        assert_eq!(rig.with(|lock| lock.remote.line(PANEL)), None, "a device turned away shown as connected");
        connected(Some(9));
        assert!(rig.typed(PANEL, RIGHT));
        rig.unlocked();
        assert!(rd::seen_at(&rd::seen_path()).is_some(), "no return marked");
    }

    // Another session of the person's (an Agent Screen's), which shares
    // the runtime folder and home: its lock screen says nothing of the
    // computer's last session, and its unlock marks no return. It showed
    // the line, and its unlock took the notices meant for the person.
    #[test]
    fn another_session_of_the_persons_leaves_their_return_alone() {
        let Some(rig) = in_own_program("remote_tests::another_session_of_the_persons_leaves_their_return_alone", false, false) else { return };
        let session = rd::Connection {
            id: 3,
            at: unix_now() - 600,
            from: "sam-macbook".into(),
            address: "100.64.0.7".into(),
            network: rd::Network::Tailscale,
            ended: Some(unix_now() - 60),
            refused: None,
            did_not_sign_in: false,
            turned_away: false,
            failed: 0,
        };
        rd::Recent { connections: vec![session] }.save_to(&rd::Recent::path()).unwrap();
        rig.reads();
        assert_eq!(rig.with(|lock| lock.remote.line(PANEL)), None, "the computer's last session shown");
        assert!(rig.typed(PANEL, RIGHT));
        rig.unlocked();
        assert_eq!(rd::seen_at(&rd::seen_path()), None, "the person's return marked");
    }

    // While a device is connected to this session (its display among
    // those the lock screen covers), only the password unlocks. Neither
    // the device's input nor a finger or a face at the computer could
    // let anyone in: the reader listened, and the device's pointer woke
    // the camera. Both come back once the device has gone.
    #[test]
    fn while_a_device_is_connected_only_the_password_unlocks() {
        let Some(rig) = in_own_program("remote_tests::while_a_device_is_connected_only_the_password_unlocks", true, true) else { return };
        // The session locks with the device connected: the reader isn't
        // asked to listen, and the device's input wakes no camera.
        rig.covers(&[PANEL, rd::OUTPUT], true);
        olo_kit::proxy().send(Msg::Activity);
        assert!(rig.with(|lock| lock.reader.is_none()), "the reader listened");
        assert!(rig.with(|lock| lock.face_last.is_none()), "the camera looked");
        assert_eq!(rig.with(|lock| lock.note()), ("Enter your password".to_owned(), false));

        // The device goes: the reader listens and the camera looks again,
        // and the reader's hint is back.
        rig.covers(&[PANEL], false);
        rig.fprint.recv_timeout(HANG_GUARD).expect("the reader wasn't asked to listen");
        olo_kit::proxy().send(Msg::Activity);
        rig.face.recv_timeout(HANG_GUARD).expect("the camera wasn't asked to look");
        let (listen, stop) = rig.with(|lock| (lock.listen, lock.reader.as_ref().map(|r| r.stop.clone()).expect("no reader listening")));
        olo_kit::proxy().send(Msg::Finger { listen, event: fingerprint::Event::Ready { swipe: false } });
        assert_eq!(rig.with(|lock| lock.note()).0, "Touch ID or enter your password");

        // Another connects: the reader stops, its hint goes from every
        // display, and what it had on its way (a match) unlocks nothing,
        // nor does a look begun before.
        rig.covers(&[PANEL, rd::OUTPUT], false);
        assert!(stop.is_stopped(), "the reader wasn't stopped");
        assert!(rig.with(|lock| lock.reader.is_none()));
        assert_eq!(rig.with(|lock| lock.note()), ("Enter your password".to_owned(), false));
        olo_kit::proxy().send(Msg::Finger { listen, event: fingerprint::Event::Match });
        olo_kit::proxy().send(Msg::Face(olo_system::face::Look::Match));
        assert!(!rig.with(|lock| lock.unlocking), "unlocked by a finger or a face while the device was connected");

        rig.with(|_| olo_kit::quit());
        rig.ended.recv_timeout(HANG_GUARD).expect("the lock didn't end");
    }
}
