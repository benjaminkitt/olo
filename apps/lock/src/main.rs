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
//! PAM begins once the person has typed something. What it asks for besides
//! the password (a code, a role) they are asked in the same field, as at the
//! login screen (apps/greeter), and its thread waits for the answer. Escape,
//! or two minutes without a key, goes back to the password.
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
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_kit::{
    AppCx, Bounds, Child, Cx, Element, FontWeight, InteractiveElement as _, KeyDownEvent, ParentElement as _, SessionLockEvent, Styled as _, View, WindowHandle, canvas, div, icons, metrics as m,
    point, px, size, style, theme,
    widgets::{TextControl, TextField, TextFieldEvent, text_field},
};
use olo_protocol::{
    passwords_link::{Link, Message, Method},
    remote_desktop as rd,
};
use olo_system::{auth, fingerprint, unanswered};
use zeroize::Zeroizing;

const APP_ID: &str = "olo.lock";
const PANEL: (f32, f32) = (340.0, 160.0);
const BELOW_CENTRE: f32 = 40.0;
/// How long a wrong answer shakes the panel.
const SHAKE: f32 = 0.4;

enum Verified {
    /// (None where PAM let them in without asking for it.)
    Password(Option<Zeroizing<String>>),
    Face,
    Finger,
}

enum Msg {
    /// PAM asks the person something, in the login numbered `login`.
    Asks { login: u64, question: auth::Question },
    /// It says something while they wait, and whether that is an error.
    Says { login: u64, text: String, error: bool },
    /// What that login came to.
    Password {
        login: u64,
        result: Result<Option<Zeroizing<String>>, auth::Refusal>,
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
    /// A screen says: this was entered in its `panel` ([`Shown::panel`]),
    /// for what the field was for then ([`Shown::turn`]).
    Submit { panel: u64, turn: u64, text: Zeroizing<String> },
    /// A screen says: the field's text changed, and whether the person has
    /// had the time to read a refusal that shows.
    Typed { read: bool },
    /// A screen says: a key was pressed.
    Key,
    /// A screen says: Escape was pressed.
    Back,
    /// PAM's question has waited for as long as it may.
    Unanswered,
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
    /// PAM is at work.
    Checking,
    /// PAM waits for an answer.
    Asked,
    Error(String),
}

/// The one lock, on the app's looper.
struct Lock {
    passwords: Option<Link>,
    worker: std::sync::mpsc::Sender<std::thread::JoinHandle<()>>,
    user: String,
    status: Status,
    /// The logins begun, and those given up. What a thread of an earlier
    /// login says isn't heard.
    login: u64,
    /// To the thread of the login under way, for what PAM asks. (Dropped,
    /// its question gets no answer and the login ends.)
    answers: Option<mpsc::Sender<Zeroizing<String>>>,
    /// What the field is for, where that isn't the password, and whether the
    /// answer is shown as it is typed. It stays so while the answer is
    /// checked.
    question: Option<(String, bool)>,
    /// Counts what the field has been for ([`Shown::turn`]).
    turn: u64,
    /// Counts the times that what was typed became no business of whoever
    /// is there now ([`Shown::emptied`]).
    emptied: u64,
    /// The question a login begins with, where that isn't the password's
    /// ([`auth::Refusal::first`]).
    first: Option<String>,
    /// What PAM said in the login under way, and whether that is an error.
    said: Option<(String, bool)>,
    /// The next login may begin with what was typed during this check
    /// ([`Shown::again`]).
    again: bool,
    /// How long PAM's question has waited.
    wait: Option<unanswered::Wait>,
    /// What the fingerprint sensor last said (None: not offered).
    finger: Option<&'static str>,
    /// A finger it didn't take, and why, since the field was last for
    /// something else.
    finger_refused: Option<&'static str>,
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
    /// the computer. And that device's connection, as last read then.
    by_device: bool,
    device: Option<u64>,
    /// Every output's window.
    screens: Vec<(String, WindowHandle<Screen>)>,
    /// The displays of the desktop, by connector, in the order the panel
    /// tries them (`olo_protocol::password_displays`), as app_server last
    /// said (empty until it has: every window has the panel then).
    desktop: Vec<String>,
    /// The windows with the panel, as the screens were last told, and the
    /// number each got with it ([`Shown::panel`]).
    panels: Vec<(olo_kit::WindowId, u64)>,
    /// The last number given.
    panels_given: u64,
    /// As last read (None: not yet).
    remote: Option<Remote>,
}

/// The person at the panel, as PAM's thread asks them.
struct AtPanel {
    login: u64,
    lock: olo_kit::Proxy,
    answers: mpsc::Receiver<Zeroizing<String>>,
}

impl auth::Person for AtPanel {
    fn answer(&mut self, question: auth::Question) -> Option<Zeroizing<String>> {
        self.lock.send(Msg::Asks { login: self.login, question });
        self.answers.recv().ok()
    }

    fn told(&mut self, text: &str, error: bool) {
        self.lock.send(Msg::Says { login: self.login, text: text.to_owned(), error });
    }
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
            login: 0,
            answers: None,
            question: None,
            turn: 0,
            emptied: 0,
            first: None,
            said: None,
            again: false,
            wait: None,
            finger: None,
            finger_refused: None,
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
            device: None,
            screens: Vec::new(),
            desktop: Vec::new(),
            panels: Vec::new(),
            panels_given: 0,
            remote: None,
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
                // A device can reconnect while this listener waits for
                // its predecessor to release the reader.
                if s.is_stopped() {
                    return;
                }
                match fingerprint::enrolled(&user) {
                    Ok(true) if s.is_stopped() => return,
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
        self.finger_refused = None;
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
        let device_here = self.screens.iter().any(|(output, _)| output == rd::OUTPUT);
        if self.device_here != device_here {
            self.someone_else();
        }
        self.device_here = device_here;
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

    /// Check what was typed through PAM, on a thread: the password, or the
    /// answer to the question a login begins with. A wrong one counts
    /// against `device`, the connection it was typed on, and only if that
    /// connection is still there once PAM has answered: one that took its
    /// place meanwhile didn't type it, and nobody is charged. (A refusal
    /// of the account or a lockout isn't a wrong password.) A right one
    /// typed on a device's display (`by_device`) unlocks only if that
    /// connection is still there once PAM has answered.
    fn check(&mut self, text: Zeroizing<String>, by_device: bool, device: Option<u64>) {
        self.status = Status::Checking;
        self.login += 1;
        self.said = None;
        self.again = false;
        (self.by_device, self.device) = (by_device, device);
        let (answers, answered) = mpsc::channel();
        self.answers = Some(answers);
        let question = self.question.clone().map(|(question, _)| question);
        let (user, proxy, login) = (self.user.clone(), olo_kit::proxy(), self.login);
        std::thread::Builder::new()
            .name("pam".into())
            .spawn(move || {
                let device = if by_device { device.or_else(connected_id) } else { None };
                let typed = match &question {
                    Some(question) => auth::Typed::Answer { question, text: &text },
                    None => auth::Typed::Password(&text),
                };
                let result = auth::check_asking(&user, typed, &mut AtPanel { login, lock: proxy.clone(), answers: answered });
                let current = if by_device { connected_id() } else { None };
                if let (Err(refused), Some(id)) = (&result, device)
                    && refused.wrong_password
                    && current == Some(id)
                    && let Err(e) = rd::tell_wrong_at_lock(&rd::lock_wrong_path(), id)
                {
                    tracing::warn!("Remote Desktop's count of wrong passwords: {e}");
                }
                let same_device = !by_device || (device.is_some() && current == device);
                proxy.send(Msg::Password { login, result, same_device });
            })
            .expect("thread");
    }

    /// The field is for what the next login begins with: the password, or
    /// what PAM asks first.
    fn begin_with(&mut self, status: Status) {
        self.status = status;
        self.answers = None;
        self.question = self.first.clone().map(|question| (question, false));
        self.turn += 1;
        self.said = None;
        self.finger_refused = None;
        self.stop_waiting();
    }

    /// The login under way is given up, and whatever it comes to unlocks
    /// nothing. What was typed goes too.
    fn give_up(&mut self) {
        self.login += 1;
        self.emptied += 1;
        self.begin_with(Status::Idle);
    }

    /// A device came, went, or took another's place. What was typed goes, and
    /// so does an answer on its way here.
    fn someone_else(&mut self) {
        if matches!(self.status, Status::Checking | Status::Asked) {
            self.give_up();
        } else {
            self.emptied += 1;
            self.turn += 1;
        }
    }

    /// PAM's question may have waited too long already, with nobody told of
    /// it yet: the computer has slept.
    fn check_waiting(&mut self) {
        if self.status == Status::Asked && self.wait.as_ref().is_some_and(unanswered::Wait::is_over) {
            self.give_up();
        }
    }

    fn stop_waiting(&self) {
        if let Some(wait) = &self.wait {
            wait.stop();
        }
    }

    /// Something was entered in `panel`.
    fn submit(&mut self, panel: u64, turn: u64, text: Zeroizing<String>) {
        // (An empty answer is one. An empty password isn't.)
        if self.unlocking || self.status == Status::Checking || turn != self.turn || text.is_empty() && self.question.is_none() {
            return;
        }
        // (The panel may have left its window on the way here. Where it
        // stayed, the answer is heard.)
        let Some(&(window, _)) = self.panels.iter().find(|(_, number)| *number == panel) else { return };
        let Some((output, _)) = self.screens.iter().find(|(_, screen)| screen.id() == window && screen.is_open()) else { return };
        // Typed on the device's display (`REMOTE-1`, which only the lock
        // screen of the session the device is in covers): the device's, with
        // its connection as last read. Typed on another display, nobody's
        // but the person's at the computer.
        let by_device = output == rd::OUTPUT;
        let device = self.remote.as_ref().and_then(|remote| remote.id).filter(|_| by_device);
        if self.status != Status::Asked {
            return self.check(text, by_device, device);
        }
        // (Only whoever typed the password answers what PAM asks after it.)
        if self.by_device != by_device || self.device.is_some() && self.device != device {
            return self.give_up();
        }
        self.status = Status::Checking;
        self.said = None;
        self.stop_waiting();
        if let Some(answers) = &self.answers {
            let _ = answers.send(text);
        }
    }

    fn unlock(&mut self, verified: Verified) {
        if self.unlocking {
            return;
        }
        self.unlocking = true;
        self.stop_fingerprint();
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
                Verified::Password(None) => {}
                Verified::Password(Some(password)) => {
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

    /// [`Lock::message`], and `app`'s looper times the wait for an answer
    /// where that has no timer.
    fn hear(&mut self, msg: Msg, app: &mut AppCx) {
        self.message(msg);
        if let Some(left) = self.wait.as_ref().and_then(unanswered::Wait::wakes_in) {
            app.looper().after(left, |_| olo_kit::proxy().send(Msg::Unanswered));
        }
    }

    fn message(&mut self, msg: Msg) {
        match msg {
            // (Of a login given up, a password found right among it.)
            Msg::Asks { login, .. } | Msg::Says { login, .. } | Msg::Password { login, .. } if login != self.login => {}
            Msg::Asks { question, .. } => {
                self.status = Status::Asked;
                self.question = match (question.text.is_empty(), question.shown) {
                    (true, false) => None,
                    (true, true) => Some((olo_kit::tr!("Your answer").to_owned(), true)),
                    (false, shown) => Some((question.text, shown)),
                };
                self.turn += 1;
                self.said = question.said;
                self.finger_refused = None;
                let wait = self.wait.get_or_insert_with(|| {
                    let proxy = olo_kit::proxy();
                    unanswered::wait(move || proxy.send(Msg::Unanswered))
                });
                wait.begin();
            }
            Msg::Says { text, error, .. } => self.said = Some((text, error)),
            Msg::Password { result: Ok(password), same_device, .. } => {
                // Unlock only if who typed the password is still who is
                // here: a device that came, went, or changed while PAM was
                // checking drops the answer and asks again.
                if self.by_device == self.device_here && same_device {
                    self.unlock(Verified::Password(password));
                } else {
                    drop(password);
                    self.give_up();
                }
            }
            Msg::Password { result: Err(refused), same_device, .. } => {
                if self.by_device != self.device_here || !same_device {
                    self.give_up();
                } else {
                    self.refused(refused);
                }
            }
            // (A listen stopped, as a device connected: not heard, a match
            // already on its way too.)
            Msg::Finger { listen, .. } | Msg::NoFinger { listen } if listen != self.listen => {}
            Msg::Finger { event: fingerprint::Event::Match, .. } => self.unlock(Verified::Finger),
            Msg::Finger { event: fingerprint::Event::Ready { swipe }, .. } => {
                self.finger = Some(if swipe { "Swipe your finger or enter your password" } else { "Touch ID or enter your password" });
            }
            Msg::Finger { event: fingerprint::Event::Retry(s), .. } => {
                self.finger = Some(fingerprint::retry_label(&s));
                self.finger_refused = self.finger;
            }
            Msg::Finger { event: fingerprint::Event::NoMatch, .. } => {
                self.finger = Some("Fingerprint not recognized");
                self.finger_refused = self.finger;
                self.shake();
            }
            Msg::Finger { event: fingerprint::Event::Failed(_), .. } | Msg::NoFinger { .. } => {
                self.finger = None;
                self.finger_refused = None;
            }
            Msg::Face(look) => {
                self.face_looking = false;
                match look {
                    // (A look begun before the device connected.)
                    _ if self.device_here => {}
                    olo_system::face::Look::Match => self.unlock(Verified::Face),
                    olo_system::face::Look::NotYou => self.face_note = Some(olo_kit::tr!("Your face wasn’t recognized.").into()),
                    _ => {}
                }
            }
            Msg::Submit { panel, turn, text } => {
                self.activity();
                self.check_waiting();
                self.submit(panel, turn, text);
            }
            Msg::Typed { read } => {
                self.activity();
                if read && matches!(self.status, Status::Error(_)) {
                    self.status = Status::Idle;
                }
            }
            Msg::Key => {
                self.check_waiting();
                if let Some(wait) = self.wait.as_ref().filter(|_| self.status == Status::Asked) {
                    wait.begin();
                }
            }
            Msg::Back => {
                if self.status == Status::Asked {
                    self.give_up();
                }
            }
            // (A key may have come since.)
            Msg::Unanswered => {
                if let Some(wait) = &self.wait {
                    wait.woken();
                }
                self.check_waiting();
            }
            Msg::Activity => self.activity(),
            Msg::Displays => {}
            Msg::Desktop(names) => self.desktop = names,
            Msg::Remote(remote) => {
                // (Another device on the same display.)
                if self.device_here && self.remote.as_ref().is_some_and(|last| last.id != remote.id) {
                    self.someone_else();
                }
                self.remote = Some(remote);
            }
        }
        self.tell_screens();
    }

    /// PAM refused what the person typed.
    fn refused(&mut self, refused: auth::Refusal) {
        // (An account that has expired or is locked refuses the right
        // password too: PAM or a notice says which. Where the person answered
        // more than the password, PAM doesn't say what was wrong. Nor is the
        // password where it went to a question for something else.)
        let password = refused.wrong_password && !refused.questioned && refused.first.is_none();
        let refusal = if password { olo_kit::tr!("Incorrect password") } else { olo_kit::tr!("Can’t unlock") };
        // (Nothing else was said, with the refusal or since the password was
        // typed: the person hasn't had the time to read it.)
        self.again = password && self.said.is_none() && matches!(refused.error, auth::AuthError::Denied(_));
        if refused.wrong_password || refused.first.is_some() {
            self.first = refused.first;
        }
        self.begin_with(Status::Error(match refused.error {
            auth::AuthError::Unavailable(m) => olo_kit::tr!("Can’t check passwords ({})", m),
            auth::AuthError::Denied(why) if !password => format!("{refusal}\n{why}"),
            auth::AuthError::Told(auth::Said::Error, why) if refused.questioned => format!("{refusal}\n{why}"),
            // (A module's error alone; its notices under the refusal.)
            error => error.shown(refusal),
        }));
        // (Not for an account refused, or PAM unusable: the password may well
        // be right.)
        if refused.wrong_password || refused.questioned {
            self.shake();
        }
    }

    /// What shows under the field, over PAM's question where it asks one
    /// (nothing, where that is all there is to say).
    fn note(&self) -> (String, bool) {
        match &self.status {
            Status::Checking => self.said.clone().unwrap_or_else(|| (olo_kit::tr!("Checking…").to_owned(), false)),
            Status::Error(e) => (e.clone(), true),
            Status::Asked if self.said.is_some() => self.said.clone().unwrap_or_default(),
            _ if self.question.is_some() => (self.finger_refused.map(olo_kit::words::tr).unwrap_or_default().to_owned(), false),
            _ => (
                match (self.finger, &self.face_note) {
                    (Some(f), _) => olo_kit::words::tr(f).to_owned(),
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
        let with_panel: Vec<_> = (0..self.screens.len()).filter(|&i| self.has_panel(i)).map(|i| self.screens[i].1.id()).collect();
        self.panels.retain(|(window, _)| with_panel.contains(window));
        for window in with_panel {
            if self.panels.iter().all(|(has, _)| *has != window) {
                self.panels_given += 1;
                self.panels.push((window, self.panels_given));
            }
        }
        let (note, error) = self.note();
        for (output, screen) in &self.screens {
            let shown = Shown {
                panel: self.panels.iter().find(|(window, _)| *window == screen.id()).map(|(_, number)| *number),
                note: note.clone(),
                error,
                question: self.question.clone(),
                checking: self.status == Status::Checking,
                turn: self.turn,
                emptied: self.emptied,
                again: self.again && error,
                line: self.remote.as_ref().and_then(|remote| remote.line(output)),
            };
            screen.messenger().send(ScreenMsg::Shown(shown));
        }
    }
}

/// What a screen shows of the lock.
#[derive(Clone, Default, PartialEq)]
struct Shown {
    /// It has the panel asking for the password: a number of its own for as
    /// long as it keeps it. One that lost the panel and has it again has
    /// another.
    panel: Option<u64>,
    note: String,
    error: bool,
    /// What the field is for, as [`Lock::question`]. It is under the note but
    /// while the answer is checked.
    question: Option<(String, bool)>,
    /// PAM is at work. A password can be typed for the next login meanwhile,
    /// but no answer to a question: the field may show its text, and the
    /// next thing people type could be their password.
    checking: bool,
    /// Which answer the field is for, by its number: an answer for another
    /// one isn't taken.
    turn: u64,
    /// What was typed goes each time this changes: another person may be
    /// here, or the person went back.
    emptied: u64,
    /// The password was wrong and nothing else was said: one entered during
    /// the check goes on to the next login.
    again: bool,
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
    /// The first workspace's desktop colour (as the settings had it).
    desktop: [u8; 3],
    field: Child<TextField>,
    shown: Shown,
    /// Return was pressed during a check, when the field's text had been
    /// written this often (`TextField::written`).
    entered: Option<u64>,
    /// The answer it sent last, by its number ([`Shown::turn`]).
    sent: Option<u64>,
    /// There was text in the field as the refusal that shows came: the
    /// person was typing, and hasn't had the time to read it.
    unread: bool,
    shake: Option<Instant>,
    /// When it last said someone is there.
    told: Cell<Option<Instant>>,
}

impl Screen {
    fn new(user: String, name: String, desktop: [u8; 3], cx: &mut Cx<Self>) -> Screen {
        let field = text_field(cx, |f| f.name("Password").password(true).hint("Password"));
        cx.subscribe(&field, |screen: &mut Screen, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => screen.enter(cx),
            TextFieldEvent::Changed => {
                screen.unread &= screen.any(cx);
                olo_kit::proxy().send(Msg::Typed { read: !screen.unread });
            }
            _ => olo_kit::proxy().send(Msg::Activity),
        });
        // The clock ticks on the minute.
        cx.after(olo_kit::clock::to_next_minute(), ScreenMsg::Minute);
        Screen { user, name, desktop, field, shown: Shown::default(), entered: None, sent: None, unread: false, shake: None, told: Cell::new(None) }
    }

    /// Return was pressed. During a check it is kept, for the password typed
    /// since.
    fn enter(&mut self, cx: &mut Cx<Self>) {
        let any = self.any(cx);
        if self.checking() {
            self.entered = any.then(|| self.field.read(cx).written());
        } else if any || self.shown.question.is_some() {
            self.submit(cx);
        }
    }

    /// What was entered goes to the lock, and leaves the field.
    fn submit(&mut self, cx: &mut Cx<Self>) {
        let Some(panel) = self.shown.panel else { return };
        let text = Zeroizing::new(self.field.read(cx).text().to_owned());
        self.empty(cx);
        self.sent = Some(self.shown.turn);
        self.enable(cx);
        olo_kit::proxy().send(Msg::Submit { panel, turn: self.shown.turn, text });
        cx.invalidate();
    }

    /// PAM is at work, or will be once the lock has heard what was entered.
    fn checking(&self) -> bool {
        self.shown.checking || self.sent == Some(self.shown.turn)
    }

    /// Whether there is anything in the field.
    fn any(&self, cx: &Cx<Self>) -> bool {
        !self.field.read(cx).text().is_empty()
    }

    /// Return is kept, and nothing has changed in the field since.
    fn kept(&self, cx: &Cx<Self>) -> bool {
        self.entered == Some(self.field.read(cx).written())
    }

    fn empty(&mut self, cx: &mut Cx<Self>) {
        (self.entered, self.unread) = (None, false);
        self.field.update(cx, |f, cx| f.clear_secret(cx));
    }

    /// The field takes nothing while the answer to a question is checked.
    fn enable(&self, cx: &mut Cx<Self>) {
        let takes = self.shown.question.is_none() || !self.checking();
        if self.field.read(cx).enabled() != takes {
            self.field.update(cx, |f, cx| f.set_enabled(takes, cx));
        }
    }

    /// The field is for another answer than it was. What was typed for the
    /// last one has gone: a password would be there to read in a field that
    /// shows its text.
    fn ask_for(&self, cx: &mut Cx<Self>) {
        let (name, hint, shows) = match &self.shown.question {
            Some((question, shows)) => (question.clone(), "", *shows),
            None => ("Password".to_owned(), "Password", false),
        };
        self.field.update(cx, |f, cx| {
            f.set_password(!shows, cx);
            f.set_name(name, cx);
            f.set_hint(hint, cx);
        });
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
                let before = std::mem::replace(&mut self.shown, shown);
                let another = before.question != self.shown.question;
                // (A panel gone to another display leaves nothing typed
                // behind, and no answer to wait for: the lock may not have
                // taken it.)
                let gone = before.panel.is_some() && before.panel != self.shown.panel;
                if gone {
                    self.sent = None;
                }
                if another || gone || before.emptied != self.shown.emptied {
                    self.empty(cx);
                }
                if another {
                    self.ask_for(cx);
                }
                if self.shown.error && !before.error {
                    self.unread = self.any(cx);
                }
                self.enable(cx);
                if !self.checking() {
                    let kept = self.kept(cx);
                    self.entered = None;
                    if kept && self.shown.again {
                        self.submit(cx);
                    }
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
                let ink = style::c(olo_theme::readable(p.desktop_text, dimmed, 4.5));
                let x = bounds.center().x;
                let y = bounds.top() + bounds.size.height * 0.22;
                style::label(g2, x, y, style::Align::Center, time.clone(), 72.0, style::ui_font(FontWeight::BOLD), ink);
                style::label(g2, x, y + px(56.0), style::Align::Center, date.clone(), 20.0, style::ui_font(FontWeight::BOLD), ink);
            }
        })
        .paint_key(style::key((&time, &date, self.desktop)))
        .absolute()
        .inset_0();
        let key = |_: &mut Screen, e: &KeyDownEvent, cx: &mut Cx<Screen>| match e.keystroke.key.as_str() {
            // (Return held down since the last answer is none to this question.)
            "enter" if e.is_held => cx.stop_propagation(),
            "escape" => olo_kit::proxy().send(Msg::Back),
            _ => olo_kit::proxy().send(Msg::Key),
        };
        // Someone there: the camera looks again.
        let mut root = div().relative().size_full().child(backdrop).capture_key_down(cx.listener(key)).on_mouse_move(cx.listener(|screen: &mut Screen, _, _| {
            if screen.told.get().is_none_or(|at| at.elapsed() >= ACTIVITY_EVERY) {
                screen.told.set(Some(Instant::now()));
                olo_kit::proxy().send(Msg::Activity);
            }
        }));
        if self.shown.panel.is_some() {
            root = root.child(self.panel(cx));
            // Typing always lands in the field.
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
        // (A password entered during the check goes on being checked.)
        let (note, error) = if self.checking() && !self.shown.checking { (olo_kit::tr!("Checking…").to_owned(), false) } else { (self.shown.note.clone(), self.shown.error) };
        let question = self.shown.question.as_ref().filter(|_| !self.checking()).map(|(question, _)| question.clone()).unwrap_or_default();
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
                style::label(g, text_x, y, style::Align::Left, user.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::secondary_text(&p));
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
        let color = if error { style::c(olo_theme::readable(p.failure, p.panel_background, 4.5)) } else { style::secondary_text(&p) };
        let remote = self.shown.line.clone();
        let below = if remote.is_some() { olo_kit::REMOTE_LINE_GAP + olo_kit::REMOTE_LINE_HEIGHT } else { 0.0 };
        let room = (f32::from(cx.viewport_size().height) - PANEL.1) / 2.0 - BELOW_CENTRE - inset - below;
        let first = inset + 64.0 + inset + m::CONTROL_HEIGHT + inset + 4.0;
        // (Two texts have a row and a gap more than one. The question has its
        // room first, since nobody can go on without it.)
        let mut more = if note.is_empty() || question.is_empty() { 0.0 } else { olo_kit::NOTE_ROW + m::TIGHT };
        let mut text = |text: String| {
            let text = (!text.is_empty()).then(|| olo_kit::PanelNote::new(text, PANEL.0 - 2.0 * inset, room - more))?;
            more += text.growth();
            Some(text)
        };
        let question = text(question);
        let note = text(note);
        let under = note.as_ref().map_or(0.0, |note| note.growth() + olo_kit::NOTE_ROW + m::TIGHT);
        let note = note.map(|note| note.paragraph(inset, first, color));
        let question = question.map(|question| question.paragraph(inset, first + under, style::c(p.panel_text)));
        let panel = div().relative().left(px(dx)).w(px(PANEL.0)).h(px(PANEL.1 + more)).child(face).child(field).children(note).children(question).id("panel");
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
    // SAFETY: no thread has been started yet.
    unsafe { auth::speak_the_computers_language() };
    let (worker, finished) = std::sync::mpsc::channel();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    olo_kit::run(APP_ID, |app: &mut AppCx| {
        // Remote Desktop can briefly leave Lock without a display.
        // Keep the same prompt until unlock or the session lock ends.
        olo_kit::stay_resident();
        let user = auth::current_user().unwrap_or_else(|| "user".into());
        let name = auth::full_name(&user).unwrap_or_else(|| user.clone());
        let desktop = olo_kit::settings::current().unwrap_or_default().workspace_color(0);
        let lock = Rc::new(RefCell::new(Lock::new(passwords, worker, user.clone())));
        let l = lock.clone();
        olo_kit::message_handler(app, move |m, app| {
            if let Ok(m) = m.downcast::<Msg>() {
                l.borrow_mut().hear(*m, app);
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
            move |_, cx| Screen::new(user.clone(), name.clone(), desktop, cx),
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

#[cfg(all(test, debug_assertions))]
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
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
                |cx| Screen::new("sam".into(), "Sam".into(), [0; 3], cx),
                move |screen, cx| screen.message(ScreenMsg::Shown(Shown { panel: Some(1), note: told, error: true, ..Shown::default() }), cx),
            );
            // (An agent reads all of it, with what isn't shown.)
            let label = nodes.iter().find(|n| n.name.as_deref() == Some(&note)).expect("the refusal, whole");
            assert!(label.y + label.height < 800.0, "refusal ends at {}", label.y + label.height);
        }
    });
}

#[test]
fn a_stopped_reader_leaves_no_retry_on_the_next_prompt() {
    test_language::in_language("de", || {
        let mut lock = Lock::new(None, std::sync::mpsc::channel().0, "sam".into());
        let retry = || fingerprint::Event::Retry(fingerprint::describe("verify-finger-not-centered").into());
        lock.message(Msg::Finger { listen: 0, event: retry() });
        assert_eq!(lock.note().0, "Legen Sie den Finger mittig auf den Sensor.");
        // A login can start with a question instead of a password.
        lock.first = Some("Sample prompt".into());
        lock.begin_with(Status::Idle);
        lock.message(Msg::Finger { listen: 0, event: retry() });
        olo_kit::words::set("ja");
        assert_eq!(lock.note().0, "センサーの中央に指を置いてください。");
        lock.stop_fingerprint();
        lock.message(Msg::Finger { listen: 0, event: retry() });
        assert_eq!(lock.note().0, "");
        lock.message(Msg::Finger { listen: 1, event: retry() });
        lock.message(Msg::NoFinger { listen: 1 });
        assert_eq!(lock.note().0, "");
        assert_eq!(lock.question, Some(("Sample prompt".into(), false)));
    });
}

#[test]
fn a_password_error_takes_precedence_over_the_reader_hint_until_typing() {
    olo_kit::words::set("ja");
    let mut lock = Lock::new(None, std::sync::mpsc::channel().0, "sam".into());
    lock.face_looking = true; // Typing cannot start a camera check in this test.
    lock.message(Msg::Finger { listen: 0, event: fingerprint::Event::Ready { swipe: true } });
    lock.message(Msg::Password { login: 0, result: Err(auth::AuthError::Unavailable("EIO".into()).into()), same_device: true });
    assert_eq!(lock.note(), ("パスワードを確認できません（EIO）".into(), true));
    lock.message(Msg::Typed { read: true });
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
            lock.message(Msg::Password { login: 0, result: Err(auth::Refusal { wrong_password, ..error.into() }), same_device: true });
            assert_eq!(lock.note(), (says, true));
        }
    });
}

/// Remote Desktop's side of the lock screen, each test in a program of
/// its own: the lock as `main` makes it, a runtime and a state folder of
/// the test's own (Remote Desktop used here: its kept folder is there),
/// and a private PAM stack that asks for the password and knows
/// [`RIGHT`](remote_tests::RIGHT). The service is the files it reads.
/// Only debug builds use the test's PAM rules and fingerprint bus.
#[cfg(all(test, debug_assertions))]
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
        fprint: mpsc::Receiver<std::os::unix::net::UnixStream>,
        face: mpsc::Receiver<std::os::unix::net::UnixStream>,
        /// The threads the lock leaves the program to wait for.
        worker: mpsc::Receiver<JoinHandle<()>>,
        ended: mpsc::Receiver<()>,
    }

    /// Runs `test` (`remote_tests::NAME`) in a program of its own, the
    /// person's own session there or another of theirs (`real`). Here,
    /// once it has passed there, None; there, the lock. With `readers`,
    /// fprintd's bus and the face service's are the test's own, and no
    /// password is checked (a private PAM service keeps the reader off).
    fn in_own_program(test: &str, real: bool, readers: bool) -> Option<Rig> {
        let mut home = None;
        let ran = olo_kit::lint::own_program_with(test, |child| {
            // PAM rules, the bus addresses and check.sh all name this folder.
            let folder = test_dir::with_limit("lock-", 107 - "/fprint".len());
            let safe = folder.path().as_os_str().as_encoded_bytes().iter().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(b));
            let dir = home.insert(if safe { folder } else { test_dir::create("/var/tmp".as_ref(), "lock-", 6) }).path();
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
                .env("HOME", dir)
                .env("XDG_RUNTIME_DIR", dir)
                .env("XDG_STATE_HOME", dir.join("state"))
                .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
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
            return None;
        }
        let (told, answers) = mpsc::channel();
        let (worker, waited) = mpsc::channel();
        // Each test can hang up or hold a reader's bus connection open.
        let stand_in = |name: &str| {
            let (heard, hears) = mpsc::channel();
            if readers {
                let run = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
                let listener = std::os::unix::net::UnixListener::bind(run.join(name)).unwrap();
                std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        if heard.send(stream).is_err() {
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
            olo_kit::message_handler(app, move |m, app| match m.downcast::<Probe>() {
                Ok(probe) => probe(&mut lock),
                Err(m) => {
                    if let Ok(m) = m.downcast::<Msg>() {
                        let answer = match &*m {
                            Msg::Password { result, .. } => Some(result.is_ok()),
                            _ => None,
                        };
                        lock.hear(*m, app);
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
            self.with(|lock| lock.message(Msg::Remote(Remote::read())));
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
            self.with(move |lock| cover(lock, outputs, locked));
        }

        /// `text` entered on the display `output`, for what the field there
        /// is for.
        fn enters(&self, output: &str, text: &str) {
            self.enters_before(output, text, |_| ());
        }

        /// The same, which the lock hears only after `news`.
        fn enters_before(&self, output: &str, text: &str, news: impl FnOnce(&mut Lock) + Send + 'static) {
            let (window, text) = (self.window(output), text.to_owned());
            self.with(move |lock| {
                // (The window is on a looper of its own, and the lock's is here.)
                let (tx, rx) = mpsc::channel();
                window.update(move |screen, cx| {
                    screen.field.update(cx, |field, cx| field.set_text(text, cx));
                    screen.submit(cx);
                    tx.send(()).unwrap();
                });
                rx.recv_timeout(HANG_GUARD).expect("the window takes the text");
                news(lock);
            });
        }

        /// `password` typed on the display `output`: whether PAM let it in.
        fn typed(&self, output: &str, password: &str) -> bool {
            self.enters(output, password);
            self.answers.recv_timeout(HANG_GUARD).expect("no answer to the password")
        }

        /// A key pressed on the display `output`, as the keyboard has it.
        fn presses(&self, output: &str, key: &str) {
            self.key(output, key, false);
        }

        /// The same, or repeated as it `is_held` down.
        fn key(&self, output: &str, key: &str, is_held: bool) {
            let types = (key.chars().count() == 1).then(|| key.to_owned());
            let keystroke = olo_kit::Keystroke { key: key.into(), key_char: types, ..Default::default() };
            let (tx, rx) = mpsc::channel();
            self.window(output).update(move |_, cx| tx.send(cx.headless_key_event(KeyDownEvent { keystroke, is_held })).unwrap());
            rx.recv_timeout(HANG_GUARD).unwrap().recv_timeout(HANG_GUARD).expect("the window takes the key");
        }

        /// What an input method did on the display `output`.
        fn composes(&self, output: &str, event: olo_kit::TextInputEvent) {
            let (tx, rx) = mpsc::channel();
            self.window(output).update(move |_, cx| {
                cx.headless_text_input(event);
                tx.send(()).unwrap();
            });
            rx.recv_timeout(HANG_GUARD).expect("the window takes the text");
        }

        /// Nobody has entered anything the lock took: it asks as it did.
        fn still_asks(&self, output: &str, note: &str, why: &str) {
            // (What was typed there has gone from its window to the lock.)
            olo_kit::lint::drawn(&self.window(output), |_| ());
            assert_eq!(self.with(|lock| lock.note()), (note.to_owned(), false), "{why}");
        }

        /// `text` typed on the display `output`, and Return.
        fn types(&self, output: &str, text: &str) {
            olo_kit::lint::until_drawn(&self.window(output), "a field that takes text", |screen, cx| screen.field.read(cx).enabled() && screen.field.is_focused(cx));
            olo_kit::lint::drawn(&self.window(output), |_| ());
            for key in text.chars() {
                self.presses(output, &key.to_string());
            }
            self.presses(output, "enter");
        }

        fn window(&self, output: &str) -> WindowHandle<Screen> {
            let output = output.to_owned();
            self.with(move |lock| lock.screens.iter().find(|(o, _)| *o == output).expect("a display covered").1.clone())
        }

        /// Once the display `output` shows `note` over `question`: what is in
        /// its field.
        fn shows(&self, output: &str, note: &str, question: &str) -> String {
            let window = self.window(output);
            let shown = (note.to_owned(), question.to_owned());
            olo_kit::lint::until_drawn(&window, &format!("{shown:?}"), move |screen, _| {
                let question = screen.shown.question.as_ref().map(|(question, _)| question.as_str());
                (screen.shown.note.as_str(), question.unwrap_or_default()) == (&shown.0, &shown.1)
            });
            let (tx, rx) = mpsc::channel();
            window.update(move |screen, cx| tx.send(screen.field.read(cx).text().to_owned()).unwrap());
            rx.recv_timeout(HANG_GUARD).unwrap()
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

    /// `lock` covers `outputs`, each with the window it has or a new one.
    fn cover(lock: &mut Lock, outputs: Vec<String>, locked: bool) {
        let screens = outputs
            .into_iter()
            .map(|output| match lock.screens.iter().find(|(o, _)| *o == output) {
                Some(kept) => kept.clone(),
                None => {
                    let user = lock.user.clone();
                    (output, olo_kit::open_window(olo_kit::WindowOptions::new("Locked", 640.0, 400.0), move |cx| Screen::new(user.clone(), user, [0; 3], cx)))
                }
            })
            .collect();
        lock.covered(screens, locked);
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

    /// The next login's password isn't answered until [`go_on`].
    fn hold() {
        std::fs::write(olo_xdg::runtime_dir().join("hold"), b"").unwrap();
    }

    fn go_on() {
        std::fs::remove_file(olo_xdg::runtime_dir().join("hold")).unwrap();
    }

    /// Once PAM has the password it holds.
    fn in_pam() {
        let (start, in_pam) = (Instant::now(), olo_xdg::runtime_dir().join("in-pam"));
        while !in_pam.exists() {
            assert!(start.elapsed() < HANG_GUARD, "PAM script never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_file(&in_pam);
    }

    /// PAM's modules from the next login on: PASSWORD asks for the password
    /// (CHECK is its module), and ASKS for something else
    /// (`tools/dev/pam_asks.rs`).
    fn pam(auth: &str) {
        // (Cargo's `examples` folder is beside one of those this program is in.)
        let program = std::env::current_exe().unwrap();
        let module = program.ancestors().map(|folder| folder.join("examples/libpam_asks_lock.so")).find(|module| module.exists());
        let module = module.expect("the module isn't built: test the whole package (jato cargo test -p olo-lock)");
        let check = format!("pam_exec.so expose_authtok quiet {}", olo_xdg::runtime_dir().join("check.sh").display());
        let auth = auth.replace("PASSWORD", "auth [success=1 default=ignore] CHECK\nauth requisite pam_deny.so").replace("CHECK", &check).replace("ASKS", &module.display().to_string());
        let service = PathBuf::from(std::env::var_os("OLO_PAM_CONFDIR").unwrap()).join("lock");
        std::fs::write(service, format!("{auth}\naccount required pam_permit.so\n")).unwrap();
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
        rig.covers(&[PANEL, rd::OUTPUT], false);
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
        // 1. Device submits the right password on REMOTE-1, then leaves
        // before PAM answers: computer stays locked.
        connected(Some(7));
        rig.reads();
        rig.covers(&[PANEL, rd::OUTPUT], true);
        hold();
        rig.enters(rd::OUTPUT, RIGHT);
        in_pam();
        rig.covers(&[PANEL], false);
        go_on();
        assert!(rig.answers.recv_timeout(HANG_GUARD).expect("no PAM answer"));
        assert!(!rig.with(|lock| lock.unlocking), "unlocked after REMOTE-1 left");
        assert_eq!(rig.with(|lock| lock.note()), ("Enter your password".to_owned(), false));

        // 2. Device submits the right password on REMOTE-1, then another
        // device replaces it while REMOTE-1 stays covered: stays locked.
        connected(Some(7));
        rig.reads();
        rig.covers(&[PANEL, rd::OUTPUT], false);
        hold();
        rig.enters(rd::OUTPUT, RIGHT);
        in_pam();
        connected(Some(8));
        go_on();
        assert!(rig.answers.recv_timeout(HANG_GUARD).expect("no PAM answer"));
        assert!(!rig.with(|lock| lock.unlocking), "unlocked for a replacement device");
        assert_eq!(rig.with(|lock| lock.note()), ("Enter your password".to_owned(), false));

        // 3. Person submits the right password at the computer, then a
        // device connects before PAM answers: stays locked.
        connected(None);
        rig.reads();
        rig.covers(&[PANEL], false);
        hold();
        rig.enters(PANEL, RIGHT);
        in_pam();
        rig.covers(&[PANEL, rd::OUTPUT], false);
        go_on();
        assert!(rig.answers.recv_timeout(HANG_GUARD).expect("no PAM answer"));
        assert!(!rig.with(|lock| lock.unlocking), "unlocked for a device that arrived mid-check");
        assert_eq!(rig.with(|lock| lock.note()), ("Enter your password".to_owned(), false));

        // 4. The device entered it, and another took its place before the
        // lock heard so. It was checked as the newcomer's.
        let asks = "Enter your password";
        connected(Some(7));
        rig.reads();
        rig.enters_before(rd::OUTPUT, RIGHT, |lock| {
            connected(Some(8));
            lock.message(Msg::Remote(Remote::read()));
        });
        rig.still_asks(rd::OUTPUT, asks, "the last device's password was taken for the next one's");
        // The same where the panel went to another display. (Every window has
        // it until app_server has said which displays there are.)
        let panel_on = |outputs: &[&str]| {
            let displays = outputs.iter().map(|o| o.to_string()).collect();
            move |lock: &mut Lock| lock.message(Msg::Desktop(displays))
        };
        rig.enters_before(rd::OUTPUT, RIGHT, panel_on(&[PANEL]));
        rig.still_asks(PANEL, asks, "entered where every window had the panel");
        // And where the display came back with another window.
        rig.with(panel_on(&[rd::OUTPUT]));
        rig.enters_before(rd::OUTPUT, RIGHT, |lock| {
            lock.screens.retain(|(output, _)| output != rd::OUTPUT);
            cover(lock, vec![PANEL.into(), rd::OUTPUT.into()], false);
        });
        rig.still_asks(rd::OUTPUT, asks, "entered in a window that is there no more");
        rig.with(panel_on(&[PANEL]));
        rig.enters_before(PANEL, RIGHT, panel_on(&[rd::OUTPUT]));
        rig.still_asks(rd::OUTPUT, asks, "entered on a display the panel had left");
        // And where the panel left the window and came back before the lock
        // heard the answer.
        let (away, back) = (panel_on(&[PANEL]), panel_on(&[rd::OUTPUT]));
        rig.enters_before(rd::OUTPUT, RIGHT, |lock| {
            away(lock);
            back(lock);
        });
        rig.still_asks(rd::OUTPUT, asks, "entered before the panel left and came back");
        // The panel comes back to a window it had left, which takes a
        // password again.
        rig.with(panel_on(&[PANEL]));
        rig.types(PANEL, "wrong");
        assert!(!rig.answers.recv_timeout(HANG_GUARD).expect("it waits for the answer that wasn't taken"));
        // What was entered where the panel stays is checked.
        rig.with(panel_on(&[]));
        rig.enters_before(PANEL, "wrong", panel_on(&[PANEL]));
        assert!(!rig.answers.recv_timeout(HANG_GUARD).expect("the window that kept the panel wasn't heard"));

        // 5. A wrong password counts once PAM has found it so, though its
        // display has gone by then, and never against the next device.
        rig.with(panel_on(&[rd::OUTPUT]));
        for (now, count) in [(7, "7\n"), (8, "7\n")] {
            connected(Some(7));
            rig.reads();
            rig.covers(&[PANEL, rd::OUTPUT], false);
            hold();
            rig.enters(rd::OUTPUT, "wrong");
            in_pam();
            connected(Some(now));
            rig.covers(&[PANEL], false);
            go_on();
            assert!(!rig.answers.recv_timeout(HANG_GUARD).expect("no PAM answer"));
            assert_eq!(counted(), count, "the connection is {now} by then");
        }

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
        assert_eq!(rig.with(|lock| lock.remote.as_ref().unwrap().line(PANEL)), None, "a device turned away shown as connected");
        connected(Some(9));
        rig.covers(&[PANEL], false);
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
        assert_eq!(rig.with(|lock| lock.remote.as_ref().unwrap().line(PANEL)), None, "the computer's last session shown");
        rig.covers(&[PANEL], false);
        assert!(rig.typed(PANEL, RIGHT));
        rig.unlocked();
        assert_eq!(rd::seen_at(&rd::seen_path()), None, "the person's return marked");
    }

    #[test]
    fn unlocking_does_not_wait_for_the_fingerprint_bus() {
        let Some(rig) = in_own_program("remote_tests::unlocking_does_not_wait_for_the_fingerprint_bus", true, true) else { return };
        rig.covers(&[PANEL], true);
        let listen = rig.with(|lock| lock.listen);
        let enrolled = rig.fprint.recv_timeout(HANG_GUARD).expect("the reader wasn't asked to listen");
        olo_kit::proxy().send(Msg::Finger { listen, event: fingerprint::Event::Match });
        let stop = rig.fprint.recv_timeout(HANG_GUARD).expect("the reader wasn't asked to stop");
        let ended = rig.ended.recv_timeout(Duration::from_secs(5));
        drop((stop, enrolled));
        ended.expect("unlock waited for the fingerprint bus");
    }

    #[test]
    fn a_quick_remote_reconnect_cancels_the_waiting_fingerprint_listener() {
        let Some(rig) = in_own_program("remote_tests::a_quick_remote_reconnect_cancels_the_waiting_fingerprint_listener", true, true) else { return };
        // Hold the first enrollment query and its stop. The next local
        // listener must wait for both, even if a device reconnects.
        rig.covers(&[PANEL], true);
        let enrollment = rig.fprint.recv_timeout(HANG_GUARD).expect("the first local listen");
        rig.covers(&[rd::OUTPUT], false);
        let stop = rig.fprint.recv_timeout(HANG_GUARD).expect("the first stop");
        rig.covers(&[PANEL], false);
        rig.covers(&[rd::OUTPUT], false);
        let again = rig.fprint.recv_timeout(HANG_GUARD).expect("the second stop");
        drop((enrollment, stop, again));

        // A canceled listener used to open another connection here,
        // holding up the next local scan until that connection answered.
        let start = Instant::now();
        while !rig.with(|lock| lock.stopping.as_ref().unwrap().is_finished()) {
            assert!(start.elapsed() < HANG_GUARD, "the reader never stopped");
            assert!(matches!(rig.fprint.recv_timeout(Duration::from_millis(10)), Err(mpsc::RecvTimeoutError::Timeout)), "the canceled listener reached the reader");
        }
        assert_eq!(rig.with(|lock| lock.note()), ("Enter your password".to_owned(), false));

        rig.covers(&[PANEL], false);
        rig.fprint.recv_timeout(HANG_GUARD).expect("the reader did not come back on disconnect");
        rig.with(|_| olo_kit::quit());
        rig.ended.recv_timeout(HANG_GUARD).expect("the lock didn't end");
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

    #[test]
    fn a_visible_prompt_with_no_label_can_take_an_empty_answer() {
        let Some(rig) = in_own_program("remote_tests::a_visible_prompt_with_no_label_can_take_an_empty_answer", true, false) else { return };
        pam("PASSWORD\nauth requisite ASKS asks= want=");
        rig.reads();
        rig.covers(&[PANEL], true);
        rig.types(PANEL, RIGHT);
        let window = rig.window(PANEL);
        olo_kit::lint::until_drawn(&window, "the prompt after the password", |screen, _| !screen.checking());
        rig.presses(PANEL, "x");
        olo_kit::lint::drawn(&window, |_| ());
        let nodes = olo_kit::lint::nodes(&window);
        let field = nodes.iter().find(|n| n.role == "TextInput").unwrap();
        assert_eq!(field.name.as_deref(), Some("Your answer"));
        assert_eq!(field.value.as_deref(), Some("x"));
        rig.presses(PANEL, "backspace");
        rig.presses(PANEL, "enter");
        rig.unlocked();
    }

    // PAM's question after the password was answered with the password, so
    // nobody with a second factor could unlock. It is asked now, in the
    // field, under PAM's words. A wrong code is refused with the reason, and
    // counts against the device it was typed on as a wrong password does.
    #[test]
    fn a_question_after_the_password_is_asked_in_the_field() {
        let Some(rig) = in_own_program("remote_tests::a_question_after_the_password_is_asked_in_the_field", true, false) else { return };
        pam("PASSWORD\nauth requisite ASKS hidden want=1234");
        rig.reads();
        rig.covers(&[PANEL], true);
        // (Return held down through the password is no answer to the code. A
        // fresh one is, though the field is empty: a second factor may be
        // optional.)
        let refused = "Can’t unlock\nAuthentication failure";
        for code in ["4321", ""] {
            rig.types(PANEL, RIGHT);
            assert_eq!(rig.shows(PANEL, "", "Verification code:"), "");
            rig.key(PANEL, "enter", true);
            rig.still_asks(PANEL, "", "a Return held down answered the question");
            rig.types(PANEL, code);
            rig.shows(PANEL, refused, "");
        }

        connected(Some(7));
        rig.reads();
        rig.covers(&[rd::OUTPUT], false);
        rig.types(rd::OUTPUT, RIGHT);
        rig.shows(rd::OUTPUT, "", "Verification code:");
        rig.types(rd::OUTPUT, "4321");
        for _ in 0..3 {
            assert!(!rig.answers.recv_timeout(HANG_GUARD).expect("no answer to the code"));
        }
        assert_eq!(counted(), "7\n");
        rig.types(rd::OUTPUT, RIGHT);
        rig.shows(rd::OUTPUT, "", "Verification code:");
        rig.presses(rd::OUTPUT, "escape");
        assert!(!rig.answers.recv_timeout(HANG_GUARD).expect("the login never ended"));
        assert_eq!(counted(), "7\n", "a question nobody answered counted as a wrong password");
        rig.types(rd::OUTPUT, RIGHT);
        rig.shows(rd::OUTPUT, "", "Verification code:");
        rig.types(rd::OUTPUT, "1234");
        rig.unlocked();
    }

    // Where PAM asks for a code before the password, what is typed answers the
    // code. That isn't a wrong password, and the next login asks for each by
    // its name.
    #[test]
    fn a_login_that_begins_with_a_code_asks_for_it() {
        let Some(rig) = in_own_program("remote_tests::a_login_that_begins_with_a_code_asks_for_it", true, false) else { return };
        pam("auth requisite ASKS hidden want=1234\nPASSWORD");
        rig.reads();
        rig.covers(&[PANEL], true);
        rig.types(PANEL, RIGHT);
        rig.shows(PANEL, "Can’t unlock\nAuthentication failure", "Verification code:");
        rig.types(PANEL, "1234");
        rig.shows(PANEL, "Enter your password", "");
        rig.types(PANEL, RIGHT);
        rig.unlocked();
    }

    // A computer left at PAM's question is one the password was typed on.
    // Escape and the wait's end each go back to the password, and so does a
    // device that comes. The login given up unlocks nothing, though PAM lets
    // the person in without the code here.
    #[test]
    fn a_question_given_up_unlocks_nothing() {
        let Some(rig) = in_own_program("remote_tests::a_question_given_up_unlocks_nothing", true, false) else { return };
        pam("PASSWORD\nauth optional ASKS want=staff");
        rig.reads();
        rig.covers(&[PANEL], true);
        let asked = || {
            rig.types(PANEL, RIGHT);
            assert_eq!(rig.shows(PANEL, "", "Which role?"), "");
            rig.presses(PANEL, "s");
        };
        let given_up = |by: &str| {
            assert_eq!(rig.shows(PANEL, "Enter your password", ""), "", "{by}");
            let _ = rig.answers.recv_timeout(HANG_GUARD).expect("the login never ended");
            assert!(!rig.with(|lock| lock.unlocking), "unlocked after {by}");
        };
        asked();
        rig.presses(PANEL, "escape");
        given_up("Escape");
        asked();
        rig.covers(&[PANEL, rd::OUTPUT], false);
        given_up("a device came");
        rig.covers(&[PANEL], false);
        // (A wait of no time at all, begun by the question and by each key.)
        rig.with(|lock| {
            let proxy = olo_kit::proxy();
            lock.wait = Some(unanswered::Wait::new(Duration::from_nanos(1), move || proxy.send(Msg::Unanswered)).unwrap());
        });
        rig.types(PANEL, RIGHT);
        given_up("the wait");
        // The computer slept, and a key or an answer is there before the lock
        // hears that the wait is over. The key began it again, and the answer
        // went to PAM.
        for late in ["a key", "an answer"] {
            let (over, is_over) = mpsc::channel();
            rig.with(move |lock| lock.wait = Some(unanswered::Wait::new(Duration::from_nanos(1), move || _ = over.send(())).unwrap()));
            rig.types(PANEL, RIGHT);
            rig.shows(PANEL, "", "Which role?");
            is_over.recv_timeout(HANG_GUARD).expect("the wait never ended");
            if late == "a key" {
                rig.presses(PANEL, "s")
            } else {
                rig.enters(PANEL, "staff")
            }
            given_up(late);
        }
        // Where the system has no timer left for the wait, it ends all the
        // same.
        rig.with(|lock| lock.wait = Some(unanswered::Wait::without_timer(Duration::from_nanos(1))));
        rig.types(PANEL, RIGHT);
        given_up("a wait with no timer");
        rig.with(|_| olo_kit::quit());
        rig.ended.recv_timeout(HANG_GUARD).expect("the lock didn't end");
    }

    // People type the password again during "Checking…", and the first of it
    // was lost. It stays, and Return is kept, for the next login after a wrong
    // password. Neither ever goes to a question, which may show its text. A
    // refusal stays while there is text in the field that was begun before
    // it, so that it can be read.
    #[test]
    fn a_password_typed_during_the_check_is_for_the_next_login_alone() {
        let Some(rig) = in_own_program("remote_tests::a_password_typed_during_the_check_is_for_the_next_login_alone", true, false) else { return };
        rig.reads();
        rig.covers(&[PANEL], true);
        let refused = "Incorrect password";
        let begins = || {
            hold();
            rig.types(PANEL, "wrong");
            in_pam();
        };
        let answered = || rig.answers.recv_timeout(HANG_GUARD).expect("no PAM answer");
        // Typed without Return: it waits, under the refusal.
        begins();
        rig.presses(PANEL, "a");
        rig.presses(PANEL, "b");
        go_on();
        assert!(!answered());
        assert_eq!(rig.shows(PANEL, refused, ""), "ab");
        rig.presses(PANEL, "c");
        rig.presses(PANEL, "backspace");
        rig.presses(PANEL, "backspace");
        assert_eq!(rig.shows(PANEL, refused, ""), "a");
        rig.presses(PANEL, "backspace");
        assert_eq!(rig.shows(PANEL, "Enter your password", ""), "");
        // With Return, it is the next login's, unless PAM said something that
        // the person hasn't read.
        pam("auth optional pam_echo.so Two tries are left.\nPASSWORD");
        begins();
        rig.types(PANEL, "ab");
        go_on();
        assert!(!answered());
        assert_eq!(rig.shows(PANEL, "Incorrect password\nTwo tries are left.", ""), "ab");
        rig.presses(PANEL, "backspace");
        rig.presses(PANEL, "backspace");
        // Or said it after the password, where the refusal doesn't repeat it.
        pam("auth [success=2 default=ignore] CHECK\nauth optional pam_echo.so One try is left.\nauth requisite pam_deny.so");
        begins();
        rig.types(PANEL, "ab");
        go_on();
        assert!(!answered());
        assert_eq!(rig.shows(PANEL, refused, ""), "ab", "sent before the person could read what PAM said");
        rig.presses(PANEL, "backspace");
        rig.presses(PANEL, "backspace");
        // Nor is an accent begun after Return, which nobody entered.
        pam("PASSWORD");
        begins();
        rig.types(PANEL, "ab");
        rig.composes(PANEL, olo_kit::TextInputEvent::Mark("´".into()));
        go_on();
        assert!(!answered());
        assert_eq!(rig.shows(PANEL, refused, ""), "ab´", "half an accent was sent with the password");
        rig.composes(PANEL, olo_kit::TextInputEvent::Mark("".into()));
        rig.presses(PANEL, "backspace");
        rig.presses(PANEL, "backspace");
        // PAM's question empties what was typed, and takes no Return from it.
        pam("PASSWORD\nauth requisite ASKS want=staff");
        begins();
        rig.types(PANEL, RIGHT);
        go_on();
        assert!(!answered());
        assert_eq!(rig.shows(PANEL, "", "Which role?"), "");
        rig.presses(PANEL, "escape");
        assert!(!answered());
        hold();
        rig.types(PANEL, RIGHT);
        in_pam();
        rig.types(PANEL, "hunter2");
        go_on();
        assert_eq!(rig.shows(PANEL, "", "Which role?"), "");
        assert!(rig.answers.try_recv().is_err(), "what was typed ahead answered the question");
        rig.types(PANEL, "staff");
        rig.unlocked();
    }
}
