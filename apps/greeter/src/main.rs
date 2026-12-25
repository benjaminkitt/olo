//! olo-greeter: Olo's login screen, in GDM's place (see `olo_greet`).
//!
//! It runs in the login screen's own session (`olo-session --greeter`,
//! as the system's `olo-greeter` user), every display showing the
//! desktop's colour and the time, the main display the panel: who (their
//! picture and name; a choice of people when there are several), their
//! password, what PAM says, the session, and Restart, Shut Down and
//! Sleep. It asks nothing itself: the login daemon (`olo-login`) runs the
//! login through PAM and says what it says, and the greeter shows it and
//! answers the password's question. Only the password logs in (it opens
//! the person's keyring); a face or fingerprint unlocks the lock screen. Once the person is in it asks
//! for their session and quits, which ends its own session for theirs.
//!
//! What it knows (who, the daemon's connection, what was said) is kept
//! on the app's looper, apart from any window: each display's window is
//! on a looper of its own. The one with the panel is told what the panel
//! shows, takes the keyboard, and says what was chosen and typed. The
//! panel goes on the main display, or on the first that can be seen while
//! the main one is dark (`olo_kit::watch_password_displays`), and moves
//! when the displays change, as the lock screen's does.
//!
//! While a device is at the login screen through Remote Desktop
//! (`Event::Remote`, #152), a line under the panel says where it is
//! connected from; `olo-login` offers only the enrolled person and Olo's
//! session then. No session is chosen there, and the one remembered for
//! the next login stays as it was.

mod keyboard;

use std::{
    cell::RefCell,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    rc::Rc,
    sync::mpsc,
    time::Instant,
};

use olo_greet::{Event, Power, PromptKind, Request, Session, User, Way, remote::RemoteDevice};
use olo_kit::{
    Bounds, Child, Cx, Element, FontWeight, IntoElement as _, LayerKeyboard, LayerShellLayer, ParentElement as _, SharedString, Styled as _, View, WindowHandle, WindowOptions, canvas, div, icons,
    metrics as m, point, px, size, style, theme,
    widgets::{Button, MenuField, NONE_CHOSEN, TextControl, TextField, TextFieldEvent, line_up, text_field},
};
use serde::{Deserialize, Serialize};

use keyboard::{Came, Change, Keyboard, Layout};

const APP_ID: &str = "olo.greeter";
/// The panel's size (points).
const PANEL: (f32, f32) = (360.0, 160.0);
/// From the session's choice to the keyboard's under it.
const CHOICES_APART: f32 = 10.0;
/// How long a wrong answer shakes the panel.
const SHAKE: f32 = 0.4;
/// A person's picture's side (points).
const PICTURE: f32 = 64.0;

enum Msg {
    Heard(Event),
    /// The daemon's connection ended (or never was).
    Gone(String),
    /// The panel says: this person was chosen.
    Choose(usize),
    /// The panel says: this session was chosen.
    Session(usize),
    /// The keyboard layouts there are.
    Keyboard(Keyboard),
    /// The panel says: this keyboard layout was chosen.
    Layout(usize),
    /// A thread is about to have app_server change the layout: may it?
    Hold(Hold),
    /// The panel in this window says: the field takes nothing from here on,
    /// or it has a password (false).
    Held(u64, Hold, bool),
    /// What a change of the keyboard layout came to. (The field is held no
    /// more.)
    LayoutCame(Came),
    /// The panel says: the password's question was answered.
    Submit(String),
    /// The panel in this window says: the person changed the field's text, and
    /// whether there is any.
    Typed(u64, bool),
    /// This window says: the panel went to another display, and what was in
    /// the field is gone.
    Emptied(u64),
    /// The panel says: Sleep, Restart or Shut Down was pressed.
    Power(Power),
    /// A display was plugged in or unplugged.
    Displays,
    /// The displays the panel may go on, best first, as app_server says.
    Order(Vec<String>),
}

/// Who logged in last, to what, and on which of the computer's keyboard
/// layouts (the greeter's own, kept between logins).
#[derive(Default, Serialize, Deserialize)]
struct Last {
    user: Option<String>,
    session: Option<String>,
    keyboard: Option<Layout>,
}

fn last_path() -> PathBuf {
    olo_xdg::state_dir().join("greeter.json")
}

/// The field is to take nothing while the keyboard's layout changes: a
/// password is typed on one.
struct Hold {
    /// The layout is the last login's, which nobody chose now. It waits for
    /// a password that was begun or is being checked. The person's own choice
    /// doesn't.
    again: bool,
    /// Whether the layout may change now.
    answer: mpsc::Sender<bool>,
}

/// The login, on the app's looper.
struct Greeter {
    to_daemon: Option<UnixStream>,
    users: Vec<User>,
    chosen: Option<usize>,
    sessions: Vec<Session>,
    session: usize,
    keyboard: Keyboard,
    /// The keyboard's layout is changing: the field takes nothing, whichever
    /// display the panel is on.
    held: bool,
    /// A password was refused.
    refused: bool,
    /// The password's question asked (the field takes an answer).
    asking: bool,
    checking: bool,
    /// What the ways in last said (and whether it's something wrong).
    note: Option<(String, bool)>,
    /// In: their session starting.
    entering: bool,
    last: Last,
    /// Where `last` is kept (`last_path`).
    last_path: PathBuf,
    /// The first workspace's desktop colour, each display's backdrop.
    desktop: [u8; 3],
    /// A window on each display: its name, the number it arrived with
    /// (`olo_kit::display_arrivals`: one plugged back in under the same
    /// name is another), and the window. While no display is known, one
    /// window on none.
    screens: Vec<(Option<String>, u64, WindowHandle<Screen>)>,
    /// The displays the panel may go on, best first, as app_server last
    /// said (empty until it has: the first window has the panel then).
    order: Vec<String>,
    /// The device at the login screen through Remote Desktop, if one is.
    remote: Option<RemoteDevice>,
}

/// The line under the panel while `device` is at the login screen.
fn connected_from(device: &RemoteDevice) -> String {
    olo_kit::remote_desktop::connected_from(&device.name, &device.network)
}

impl Greeter {
    fn ask(&mut self, r: &Request) {
        if let Some(s) = &mut self.to_daemon {
            let line = serde_json::to_string(r).unwrap_or_default();
            if writeln!(s, "{line}").and_then(|_| s.flush()).is_err() {
                self.to_daemon = None;
            }
        }
    }

    fn user(&self) -> Option<&User> {
        self.chosen.and_then(|i| self.users.get(i))
    }

    /// Which window has the panel: the one on the first display in
    /// `order` that has one (the main display, unless it's dark), else the
    /// first window. Only one, as only one may take the keyboard.
    fn panel_at(&self) -> Option<usize> {
        let on = |name: &String| self.screens.iter().position(|(output, _, _)| output.as_ref() == Some(name));
        self.order.iter().find_map(on).or((!self.screens.is_empty()).then_some(0))
    }

    /// The window that has the panel, by its number.
    fn panel(&self) -> Option<u64> {
        self.panel_at().map(|i| self.screens[i].2.id().as_u64())
    }

    fn to_panel(&self, message: ScreenMsg) {
        if let Some(i) = self.panel_at() {
            self.screens[i].2.messenger().send(message);
        }
    }

    /// A window on every display, and none left on a display that went
    /// (the compositor closes those, but a display back under the same
    /// name may come before the old window has gone). With no display
    /// known, one window on whichever the compositor picks.
    fn sync_screens(&mut self) {
        let now: Vec<(String, u64)> = olo_kit::display_arrivals().into_iter().filter_map(|(name, arrival)| Some((name?, arrival))).collect();
        let wanted: Vec<(Option<String>, u64)> = if now.is_empty() { vec![(None, 0)] } else { now.into_iter().map(|(name, arrival)| (Some(name), arrival)).collect() };
        let (keep, gone): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.screens).into_iter().partition(|(output, arrival, window)| window.is_open() && wanted.iter().any(|(o, a)| o == output && a == arrival));
        self.screens = keep;
        for (_, _, window) in gone {
            window.close();
        }
        for (output, arrival) in wanted {
            if !self.screens.iter().any(|(o, a, _)| *o == output && *a == arrival) {
                // (The keyboard is the panel's: a window opened as the
                // first takes it until it's told otherwise.)
                let first = self.screens.is_empty();
                let window = open_screen(self.desktop, output.clone(), first);
                self.screens.push((output, arrival, window));
            }
        }
    }

    /// `i` chosen: every way in begins for them.
    fn choose(&mut self, i: usize) {
        let Some(name) = self.users.get(i).map(|u| u.name.clone()) else { return };
        self.chosen = Some(i);
        self.asking = false;
        self.checking = false;
        self.note = None;
        self.to_panel(ScreenMsg::Forget);
        let change = self.keyboard.typing(false);
        self.type_with(change);
        self.ask(&Request::Begin { user: name });
    }

    /// Have app_server make `change`, if there is one. What it came to comes
    /// as [`Msg::LayoutCame`].
    fn type_with(&self, change: Option<Change>) {
        let Some(change) = change else { return };
        let proxy = olo_kit::proxy();
        olo_kit::pool::run(move || {
            // (The person may have begun a password since it was asked for.
            // The field knows, and takes nothing until app_server is done.)
            let again = change.again;
            let may = |until: Instant| {
                let (answer, answered) = mpsc::channel();
                proxy.send(Msg::Hold(Hold { again, answer }));
                answered.recv_timeout(until.saturating_duration_since(Instant::now())).ok()
            };
            proxy.send(Msg::LayoutCame(change.make(may)));
        })
        .detach();
    }

    fn submit(&mut self, password: String) {
        if !self.asking || self.checking {
            let mut password = password;
            // SAFETY: zero bytes keep the string valid UTF-8.
            unsafe { password.as_bytes_mut().fill(0) };
            return;
        }
        self.checking = true;
        self.asking = false;
        // (Until it is refused.)
        self.keyboard.typing(true);
        self.ask(&Request::Answer { text: Some(password) });
    }

    fn heard(&mut self, msg: Msg) {
        let panel = self.panel();
        match msg {
            Msg::Heard(Event::Users { users }) => {
                self.users = users;
                let last = self.last.user.clone();
                let i = last.and_then(|l| self.users.iter().position(|u| u.name == l)).unwrap_or(0);
                if !self.users.is_empty() {
                    self.choose(i);
                }
            }
            Msg::Heard(Event::Sessions { sessions }) => {
                self.sessions = sessions;
                let last = self.last.session.clone();
                self.session = last.and_then(|l| self.sessions.iter().position(|s| s.id == l)).unwrap_or(0);
            }
            Msg::Heard(Event::Prompt { by, kind, text }) => match (by, kind) {
                (Way::Password, PromptKind::Secret | PromptKind::Visible) => {
                    self.asking = true;
                    self.checking = false;
                    // ("Password:" is what the field says; anything else, said.)
                    let plain = text.trim().trim_end_matches(':').eq_ignore_ascii_case("password");
                    if !plain {
                        self.note = Some((text.trim().to_owned(), false));
                    }
                }
                (_, PromptKind::Error) => self.note = Some((text.trim().to_owned(), true)),
                (_, _) => self.note = Some((text.trim().to_owned(), false)),
            },
            Msg::Heard(Event::Failed { by, reason }) => {
                if by == Way::Password {
                    // Refused just after an answer: the password was wrong
                    // (PAM's own words for it vary with its modules);
                    // before any, something else is, said as PAM says it.
                    let refused = self.checking || reason.contains("Authentication failure");
                    self.checking = false;
                    self.refused |= refused;
                    self.to_panel(ScreenMsg::Shake);
                    self.note = Some((if refused { olo_kit::tr!("Incorrect password").to_owned() } else { reason }, true));
                    // Asked again (every way, from the start).
                    if let Some(i) = self.chosen {
                        let note = self.note.clone();
                        self.choose(i);
                        self.note = note;
                    }
                }
            }
            Msg::Heard(Event::Authenticated { .. }) => {
                self.entering = true;
                self.note = Some((olo_kit::tr!("Welcome").to_owned(), false));
                let session = self.sessions.get(self.session).map(|s| s.id.clone());
                // (Signed in over Remote Desktop, to Olo's session, the only
                // one offered: not a choice to remember.)
                let remembered = if self.remote.is_some() { self.last.session.clone() } else { session.clone() };
                let keyboard = self.keyboard.choice().cloned().or_else(|| self.last.keyboard.take());
                self.last = Last { user: self.user().map(|u| u.name.clone()), session: remembered, keyboard };
                if let Ok(text) = serde_json::to_string(&self.last) {
                    if let Some(dir) = self.last_path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let _ = std::fs::write(&self.last_path, text);
                }
                match session {
                    Some(id) => self.ask(&Request::Start { session: id }),
                    None => self.note = Some((olo_kit::tr!("There's no session to start").to_owned(), true)),
                }
            }
            // Theirs starts as ours ends.
            Msg::Heard(Event::Started) => olo_kit::quit(),
            Msg::Heard(Event::Error { reason }) => {
                self.entering = false;
                self.note = Some((reason, true));
            }
            Msg::Heard(Event::Remote { device }) => self.remote = device,
            Msg::Gone(why) => {
                self.to_daemon = None;
                self.note = Some((olo_kit::tr!("The login service isn't answering ({})", why), true));
            }
            Msg::Choose(i) => self.choose(i),
            Msg::Session(i) => self.session = i,
            Msg::Keyboard(keyboard) => {
                let change = self.keyboard.arrived(keyboard, self.last.keyboard.as_ref());
                self.type_with(change);
            }
            Msg::Layout(i) => {
                let change = self.keyboard.choose(i);
                self.type_with(change);
            }
            Msg::Hold(hold) => {
                self.held = true;
                self.to_panel(ScreenMsg::Hold(hold));
            }
            // (An answer sent from the field, which is empty then, came
            // before this.)
            Msg::Held(from, hold, held) => {
                let may = held && !(hold.again && self.checking);
                if !may && panel == Some(from) {
                    // (This is tried again once the field is empty. Where the
                    // panel is another by now, it is.)
                    self.keyboard.typing(true);
                }
                let _ = hold.answer.send(may);
            }
            Msg::LayoutCame(came) => {
                self.held = false;
                let change = self.keyboard.changed(came);
                self.type_with(change);
            }
            Msg::Submit(password) => self.submit(password),
            Msg::Typed(from, any) => {
                if panel == Some(from) {
                    let change = self.keyboard.typing(any || self.checking);
                    self.type_with(change);
                    if self.note.as_ref().is_some_and(|(_, error)| *error) {
                        self.note = None;
                    }
                }
            }
            // (The panel may be back there by now. What went wrong is still to
            // be read: the person has typed nothing since.)
            Msg::Emptied(from) => {
                if panel == Some(from) {
                    let change = self.keyboard.typing(self.checking);
                    self.type_with(change);
                }
            }
            Msg::Power(action) => self.ask(&Request::Power { action }),
            Msg::Displays => self.sync_screens(),
            Msg::Order(order) => self.order = order,
        }
        // Another window has the panel, as displays come and go: the field is
        // empty there, and what was typed is gone with the one before. (A
        // password from that one may be being checked.)
        if self.panel() != panel {
            let change = self.keyboard.typing(self.checking);
            self.type_with(change);
        }
        self.tell_screens();
    }

    /// What shows under the field.
    fn note(&self) -> (String, bool) {
        if let Some(n) = &self.note {
            return n.clone();
        }
        if self.checking {
            return (olo_kit::tr!("Checking…").to_owned(), false);
        }
        if self.to_daemon.is_none() {
            return (olo_kit::tr!("Connecting to the login service…").to_owned(), false);
        }
        (olo_kit::tr!("Enter your password").to_owned(), false)
    }

    /// Every window is told what it shows now: the panel's, the panel;
    /// the rest, that they have none. (A window told what it shows
    /// already draws nothing again.)
    fn tell_screens(&self) {
        let (note, error) = self.note();
        let panel = Shown {
            panel: true,
            users: self.users.clone(),
            chosen: self.chosen,
            sessions: self.sessions.iter().map(|s| s.name.clone().into()).collect(),
            session: self.session,
            keyboard: self.keyboard.shown(self.refused),
            note,
            error,
            asking: self.asking && !self.checking,
            remote: self.remote.as_ref().map(|d| connected_from(d).into()),
            held: self.held,
        };
        let at = self.panel_at();
        for (i, (_, _, window)) in self.screens.iter().enumerate() {
            let shown = if Some(i) == at { panel.clone() } else { Shown::default() };
            window.messenger().send(ScreenMsg::Shown(Box::new(shown)));
        }
    }
}

/// What a window shows of the login.
#[derive(Clone, Default, PartialEq)]
struct Shown {
    /// It has the panel (and so the keyboard); the rest is the panel's.
    panel: bool,
    users: Vec<User>,
    chosen: Option<usize>,
    sessions: Vec<SharedString>,
    session: usize,
    /// The keyboard layouts to choose from, and the one typed on
    /// ([`NONE_CHOSEN`]: nobody knows). One alone is only said; none,
    /// nothing.
    keyboard: (Vec<SharedString>, usize),
    note: String,
    error: bool,
    /// The password's question is asked: the field takes an answer.
    asking: bool,
    /// The Remote Desktop line under the panel.
    remote: Option<SharedString>,
    /// But not now ([`Greeter::held`]). A password begun by then goes on.
    held: bool,
}

enum ScreenMsg {
    Shown(Box<Shown>),
    /// A wrong answer just came (the panel shakes).
    Shake,
    /// Whatever is in the field is forgotten, and it takes nothing till
    /// it's asked for again.
    Forget,
    /// The field takes nothing until it is `Shown` not to be held. (Not for
    /// the last login's layout where there is something in it.)
    Hold(Hold),
    /// The minute changed.
    Minute,
    /// The next frame of the panel's shake.
    Frame,
}

/// One display's window: the desktop's colour, the time; on the one with
/// the panel, the panel, the session and the power buttons.
struct Screen {
    desktop: [u8; 3],
    /// The panel's field (taken out while the panel is made round it).
    field: Option<Child<TextField>>,
    shown: Shown,
    /// The keyboard's layout is changing, and the field takes nothing.
    held: bool,
    /// Whether its layer takes the keyboard (`LayerKeyboard::Exclusive`):
    /// the panel's window, and no other.
    keyboard: bool,
    shake: Option<Instant>,
}

impl Screen {
    /// A display's window; `keyboard`: it takes the keyboard as it opens
    /// (it is to have the panel).
    fn new(desktop: [u8; 3], keyboard: bool, cx: &mut Cx<Self>) -> Screen {
        let field = text_field(cx, |f| f.name("Password").password(true).hint("Password"));
        field.update(cx, |f, cx| f.set_enabled(false, cx));
        cx.subscribe(&field, |screen: &mut Screen, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => screen.submit(cx),
            // (Not of the field as it is cleared: an answer sent is still
            // being checked.)
            TextFieldEvent::Changed if screen.shown.asking => screen.typed(cx),
            _ => {}
        });
        // The clock ticks on the minute.
        cx.after(olo_kit::clock::to_next_minute(), ScreenMsg::Minute);
        Screen { desktop, field: Some(field), shown: Shown { panel: keyboard, ..Shown::default() }, held: false, keyboard, shake: None }
    }

    /// The answer goes to the login, and leaves the field.
    fn submit(&mut self, cx: &mut Cx<Self>) {
        let Some(field) = &self.field else { return };
        if !self.shown.panel || !self.shown.asking {
            return;
        }
        let password = field.read(cx).text().to_owned();
        self.shown.asking = false;
        field.update(cx, |f, cx| {
            f.clear_secret(cx);
            f.set_enabled(false, cx);
        });
        olo_kit::proxy().send(Msg::Submit(password));
        cx.invalidate();
    }

    fn typed(&self, cx: &Cx<Self>) {
        olo_kit::proxy().send(Msg::Typed(cx.window_id().as_u64(), self.any(cx)));
    }

    /// Whether there is anything in the field.
    fn any(&self, cx: &Cx<Self>) -> bool {
        self.field.as_ref().is_some_and(|f| !f.read(cx).text().is_empty())
    }

    /// The field takes an answer while there is a question, or none.
    fn enable(&self, cx: &mut Cx<Self>) {
        let takes = self.shown.panel && self.shown.asking && !self.held;
        if let Some(field) = self.field.as_ref().filter(|f| f.read(cx).enabled() != takes) {
            field.update(cx, |f, cx| f.set_enabled(takes, cx));
        }
    }

    fn user(&self) -> Option<&User> {
        self.shown.chosen.and_then(|i| self.shown.users.get(i))
    }
}

impl View for Screen {
    type Message = ScreenMsg;

    fn message(&mut self, message: ScreenMsg, cx: &mut Cx<Self>) {
        match message {
            ScreenMsg::Shown(shown) => {
                // (Told what it shows already: nothing to draw again.)
                if *shown == self.shown {
                    return;
                }
                let had_panel = self.shown.panel;
                self.shown = *shown;
                // The keyboard goes with the panel.
                if self.keyboard != self.shown.panel {
                    self.keyboard = self.shown.panel;
                    cx.set_layer_keyboard(if self.keyboard { LayerKeyboard::Exclusive } else { LayerKeyboard::None });
                }
                if let Some(field) = &self.field {
                    // (A panel gone to another display leaves nothing
                    // typed behind.)
                    if had_panel && !self.shown.panel {
                        field.update(cx, |f, cx| f.clear_secret(cx));
                        olo_kit::proxy().send(Msg::Emptied(cx.window_id().as_u64()));
                    }
                }
                self.held = self.shown.held && (self.held || !self.any(cx));
                self.enable(cx);
            }
            ScreenMsg::Hold(hold) => {
                self.held = !(hold.again && self.any(cx));
                self.enable(cx);
                olo_kit::proxy().send(Msg::Held(cx.window_id().as_u64(), hold, self.held));
            }
            ScreenMsg::Forget => {
                self.shown.asking = false;
                if let Some(field) = &self.field {
                    field.update(cx, |f, cx| {
                        f.clear_secret(cx);
                        f.set_enabled(false, cx);
                    });
                }
            }
            ScreenMsg::Shake => self.shake = Some(Instant::now()),
            ScreenMsg::Minute => cx.after(olo_kit::clock::to_next_minute(), ScreenMsg::Minute),
            ScreenMsg::Frame => {}
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let [r, gr, b] = self.desktop;
        let now = olo_kit::clock::now();
        let (time, date) = (now.clock(), now.date());
        let backdrop = canvas({
            let (time, date) = (time.clone(), date.clone());
            move |g, bounds| {
                let p = theme::palette();
                style::fill_rect(g, bounds, style::c([r, gr, b, 255]));
                let ink = style::c(p.desktop_text);
                let x = bounds.center().x;
                let y = bounds.top() + bounds.size.height * 0.22;
                style::label(g, x, y, style::Align::Center, time.clone(), 72.0, style::ui_font(FontWeight::BOLD), ink);
                style::label(g, x, y + px(56.0), style::Align::Center, date.clone(), 20.0, style::ui_font(FontWeight::BOLD), ink);
            }
        })
        .paint_key(style::key((&time, &date, self.desktop)))
        .absolute()
        .inset_0();
        let mut root = div().relative().size_full().child(backdrop);
        // (The field out of the screen while the panel is made round it.)
        if self.shown.panel
            && let Some(field) = self.field.take()
        {
            root = root.child(self.panel(&field, cx)).child(power_row(cx));
            if field.read(cx).enabled() && !field.is_focused(cx) {
                field.focus(cx);
            }
            self.field = Some(field);
        }
        root
    }
}

impl Screen {
    /// The panel: the person's picture and name (or a choice of people),
    /// their password, what the ways in say, the session; shaken a moment
    /// after a wrong answer.
    fn panel(&mut self, field: &Child<TextField>, cx: &mut Cx<Self>) -> Element {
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
        let inset = m::WINDOW_INSET;
        let user = self.user().cloned();
        let several = self.shown.users.len() > 1;
        let (note, error) = (self.shown.note.clone(), self.shown.error);
        let s = cx.scale_factor();
        let picture = user.as_ref().and_then(|u| u.picture.clone());
        let face_key = style::key((user.as_ref().map(|u| (&u.full_name, &u.name)), several, &note, error));
        let face = canvas(move |g, b| {
            let p = theme::palette();
            let outer = Bounds::from_corners(b.origin - point(px(1.0), px(1.0)), b.bottom_right() + point(px(1.0), px(1.0)));
            style::fill_rect(g, outer, style::c(p.frame_focused[0]));
            style::fill_rect(g, b, style::c(p.panel_background));
            style::raised(g, b, &p);
            let well = Bounds { origin: b.origin + point(px(inset), px(inset)), size: size(px(PICTURE), px(PICTURE)) };
            let text_x = well.right() + px(inset);
            let ink = style::c(p.panel_text);
            if !several && let Some(u) = &user {
                style::label(g, text_x, well.top() + px(16.0), style::Align::Left, u.full_name.clone(), 16.0, style::ui_font(FontWeight::BOLD), ink);
                if u.full_name != u.name {
                    style::label(g, text_x, well.top() + px(38.0), style::Align::Left, u.name.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::disabled_text(&p));
                }
            }
            let color = if error { style::c(p.failure) } else { style::disabled_text(&p) };
            let note_y = b.top() + px(inset + PICTURE + inset + m::CONTROL_HEIGHT + inset + 4.0);
            let at = style::label(g, b.center().x, note_y, style::Align::Center, note.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), color);
            g.agent(olo_kit::agent::Node::label(note.clone(), at));
        })
        .paint_key(face_key)
        .absolute()
        .inset_0();
        // Their picture in a sunken well, a texture pixel to a device pixel;
        // else a person.
        let portrait_key = style::key((&picture, s.to_bits()));
        let portrait = canvas(move |g, frame| {
            let p = theme::palette();
            let well = style::inset(g, frame, 2.0);
            style::fill_rect(g, well, style::c(p.document_background));
            style::sunken(g, frame, &p, false);
            let side = PICTURE - 8.0;
            match picture.as_ref().and_then(|path| olo_kit::pictures::thumbnail(g, path, (side * s).round() as u32)) {
                Some(img) => {
                    let isz = img.size(0);
                    let (w, h) = (isz.width.0 as f32 / s, isz.height.0 as f32 / s);
                    let at = style::snap_centred(g, well.center(), w.min(side), h.min(side));
                    let _ = g.paint_image(at, olo_kit::Corners::default(), img, 0, false);
                }
                None => {
                    let at = style::snap_centred(g, well.center(), side, side);
                    icons::paint(g, at, "people");
                }
            }
        })
        .paint_key(portrait_key)
        .absolute()
        .left(px(inset))
        .top(px(inset))
        .size(px(PICTURE));
        let mut card = div().relative().left(px(dx)).top(px(40.0)).w(px(PANEL.0)).h(px(PANEL.1)).child(face).child(portrait);
        // Several people: who, chosen from a menu beside the picture.
        if several {
            let names: Vec<SharedString> = self.shown.users.iter().map(|u| u.full_name.clone().into()).collect();
            let chooser = MenuField::new("who", names, self.shown.chosen.unwrap_or(0)).on_change(|i, _| olo_kit::proxy().send(Msg::Choose(*i)));
            card = card.child(div().absolute().left(px(inset + PICTURE + inset)).right(px(inset)).top(px(inset + (PICTURE - m::CONTROL_HEIGHT) / 2.0)).child(chooser));
        }
        let control = div().absolute().left(px(inset)).right(px(inset)).top(px(inset + PICTURE + inset)).h(px(m::CONTROL_HEIGHT)).child(TextControl::new(cx, field));
        card = card.child(control);
        let mut column = div().relative().flex().flex_col().items_center().gap(px(m::SPACING)).child(card);
        // (What follows the card is moved down with it, by 40.)
        let mut below = 40.0;
        let mut above = PANEL.1 + m::SPACING;
        // A device at the login screen: where from, REMOTE_LINE_GAP under
        // the card (the column's own gap taken back), the session after it.
        if let Some(text) = self.shown.remote.clone() {
            below += olo_kit::REMOTE_LINE_GAP - m::SPACING;
            column = column.child(div().relative().top(px(below)).w(px(PANEL.0 * 2.0)).h(px(olo_kit::REMOTE_LINE_HEIGHT)).child(olo_kit::remote_line(text)));
            above = PANEL.1 + olo_kit::REMOTE_LINE_GAP + olo_kit::REMOTE_LINE_HEIGHT + CHOICES_APART;
        }
        // The session (none while a device is here: Olo's alone) and the
        // keyboard's layout, each where there's a choice, one under the
        // other and as wide.
        let has_session = self.shown.sessions.len() > 1 && self.shown.remote.is_none();
        let (layouts, layout) = &self.shown.keyboard;
        let mut choosers = Vec::new();
        if has_session {
            choosers.push(MenuField::new("session", self.shown.sessions.clone(), self.shown.session).label("Session:").label_shown_open().on_change(|i, _| olo_kit::proxy().send(Msg::Session(*i))));
        }
        if layouts.len() > 1 {
            let field = MenuField::new("keyboard", layouts.clone(), *layout).label("Keyboard:").label_shown_open().notify_reselect(true).on_change(|i, _| olo_kit::proxy().send(Msg::Layout(*i)));
            choosers.push(if *layout == NONE_CHOSEN { field.empty("Unknown") } else { field });
        }
        let choosers = line_up(choosers, 0.0);
        let width = choosers.iter().map(MenuField::natural_width).fold(0.0, f32::max).min(PANEL.0);
        let mut choosers: Vec<Element> = choosers.into_iter().map(|c| c.on_desktop().width(width).into_element()).collect();
        if let [only] = layouts.as_slice() {
            choosers.push(keyboard_name(only.clone()));
        }
        // (The panel stands where it did with the session alone under it: a
        // keyboard's row comes after a refused password, and nothing over
        // it may move.)
        let under = |row: Element| div().w(px(PANEL.0)).h(px(m::CONTROL_HEIGHT)).flex().justify_center().child(row);
        let mut choosers = choosers.into_iter();
        if has_session {
            column = column.children(choosers.next().map(|session| under(session).relative().top(px(below))));
            above += m::CONTROL_HEIGHT + CHOICES_APART;
        }
        column = column.children(choosers.next().map(|keyboard| div().absolute().left_0().right_0().top(px(40.0 + above)).flex().justify_center().child(under(keyboard))));
        div().absolute().inset_0().flex().items_center().justify_center().child(column)
    }
}

/// The one keyboard layout there is, said: there is nothing to choose.
fn keyboard_name(name: SharedString) -> Element {
    let said = olo_kit::tr!("Keyboard: {}", name);
    canvas(move |g, b| {
        let ink = style::c(theme::palette().desktop_text);
        let at = style::label_fit(g, b.center().x, b.center().y, style::Align::Center, said.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, b.size.width);
        g.agent(olo_kit::agent::Node::label(said.clone(), at));
    })
    .size_full()
}

/// A display's window (on `output`; None: wherever the compositor puts
/// it), over everything; `keyboard`: it takes the keyboard as it opens.
fn open_screen(desktop: [u8; 3], output: Option<String>, keyboard: bool) -> WindowHandle<Screen> {
    let window = WindowOptions::new("Login", 1.0, 1.0).layer("login", LayerShellLayer::Overlay, (true, true, true, true)).no_panel().layer_options(|l| {
        l.exclusive_zone = -1;
        l.keyboard = if keyboard { LayerKeyboard::Exclusive } else { LayerKeyboard::None };
        l.output = output;
    });
    olo_kit::open_window(window, move |cx| Screen::new(desktop, keyboard, cx))
}

/// Restart, Shut Down and Sleep, along the bottom.
fn power_row(_: &mut Cx<Screen>) -> Element {
    let button = |label: &'static str, action: Power| Button::new(label).on_click(move |_, _| olo_kit::proxy().send(Msg::Power(action)));
    div()
        .absolute()
        .left_0()
        .right_0()
        .bottom(px(m::WINDOW_INSET * 2.0))
        .flex()
        .justify_center()
        .gap(px(m::SPACING))
        .child(button("Sleep", Power::Suspend))
        .child(button("Restart", Power::Restart))
        .child(button("Shut Down", Power::PowerOff))
        .into_element()
}

/// The daemon's words, read on a thread and sent to the app.
fn listen(stream: UnixStream, proxy: olo_kit::Proxy) {
    std::thread::Builder::new()
        .name("login daemon".into())
        .spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Event>(&line) {
                    Ok(e) => proxy.send(Msg::Heard(e)),
                    Err(e) => tracing::warn!("from the login daemon: {e}: {line}"),
                }
            }
            proxy.send(Msg::Gone(olo_kit::tr!("its connection ended").into()));
        })
        .expect("thread");
}

fn main() {
    olo_crash::install();
    olo_kit::run(APP_ID, |app| {
        let desktop = olo_kit::settings::current().unwrap_or_default().workspace_color(0);
        let last: Last = std::fs::read_to_string(last_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let greeter = Rc::new(RefCell::new(Greeter {
            to_daemon: None,
            users: Vec::new(),
            chosen: None,
            sessions: Vec::new(),
            session: 0,
            keyboard: Keyboard::default(),
            held: false,
            refused: false,
            asking: false,
            checking: false,
            note: None,
            entering: false,
            last,
            last_path: last_path(),
            desktop,
            screens: Vec::new(),
            order: Vec::new(),
            remote: None,
        }));
        // A window on each display, over everything, following the
        // displays as they come and go; the panel's has the keyboard, on
        // the main display once app_server has said which that is.
        greeter.borrow_mut().sync_screens();
        let proxy = olo_kit::proxy();
        olo_kit::on_displays_changed(move || proxy.send(Msg::Displays));
        let proxy = olo_kit::proxy();
        olo_kit::watch_password_displays(move |order| proxy.send(Msg::Order(order)));
        let proxy = olo_kit::proxy();
        olo_kit::pool::run(move || {
            if let Some(keyboard) = keyboard::read() {
                proxy.send(Msg::Keyboard(keyboard));
            }
        })
        .detach();
        let proxy = olo_kit::proxy();
        match UnixStream::connect(olo_greet::socket_path()) {
            Ok(stream) => {
                if let Ok(reader) = stream.try_clone() {
                    listen(reader, proxy);
                }
                let mut g = greeter.borrow_mut();
                g.to_daemon = Some(stream);
                g.ask(&Request::Sessions);
                g.ask(&Request::Users);
                g.tell_screens();
            }
            Err(e) => proxy.send(Msg::Gone(e.to_string())),
        }
        olo_kit::message_handler(app, move |m, _| {
            if let Ok(m) = m.downcast::<Msg>() {
                greeter.borrow_mut().heard(*m);
            }
        });
    });
}

/// (`a_password_is_typed_on_one_layout` types in the panel, which clears it.)
#[test]
fn a_refusal_and_a_disconnect_say_why_until_the_panel_is_typed_in() {
    olo_kit::words::set("de");
    let mut greeter = Greeter {
        to_daemon: Some(UnixStream::pair().unwrap().0),
        users: vec![],
        chosen: None,
        sessions: vec![],
        session: 0,
        keyboard: Keyboard::default(),
        held: false,
        refused: false,
        asking: false,
        checking: true,
        note: None,
        entering: false,
        last: Last::default(),
        last_path: PathBuf::from("/nonexistent/greeter.json"),
        desktop: [0; 3],
        screens: Vec::new(),
        order: Vec::new(),
        remote: None,
    };
    greeter.heard(Msg::Heard(Event::Failed { by: Way::Password, reason: "Authentication failure".into() }));
    assert_eq!(greeter.note(), ("Falsches Passwort".into(), true));
    greeter.heard(Msg::Typed(0, true));
    assert_eq!(greeter.note(), ("Falsches Passwort".into(), true), "typed in a window that hasn't the panel");
    greeter.heard(Msg::Gone("EIO".into()));
    assert_eq!(greeter.note(), ("Anmeldedienst antwortet nicht (EIO)".into(), true));
    olo_kit::words::set("en");
    greeter.heard(Msg::Gone("EIO".into()));
    assert_eq!(greeter.note(), ("The login service isn't answering (EIO)".into(), true));
}

/// A sign-in over Remote Desktop goes to Olo's session, the only one
/// `olo-login` offers then, and leaves the session remembered for the
/// next login at the computer as it was (`greeter.json`).
#[test]
fn a_remote_sign_in_keeps_the_remembered_session() {
    let dir = PathBuf::from(format!("/var/tmp/olo-greeter-remembered-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let last_path = dir.join("greeter.json");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&last_path, r#"{"user":"sam","session":"gnome"}"#).unwrap();
    let last: Last = serde_json::from_str(&std::fs::read_to_string(&last_path).unwrap()).unwrap();
    let (ours, daemon) = UnixStream::pair().unwrap();
    let session = |id: &str| Session { id: id.into(), name: id.into(), command: vec![id.into()], desktop_names: vec![] };
    let mut greeter = Greeter {
        to_daemon: Some(ours),
        users: vec![User { name: "sam".into(), full_name: "Sam".into(), picture: None }],
        chosen: Some(0),
        sessions: vec![],
        session: 0,
        keyboard: Keyboard::default(),
        held: false,
        refused: false,
        asking: false,
        checking: true,
        note: None,
        entering: false,
        last,
        last_path: last_path.clone(),
        desktop: [0; 3],
        screens: Vec::new(),
        order: Vec::new(),
        remote: None,
    };
    greeter.heard(Msg::Heard(Event::Remote { device: Some(RemoteDevice { name: "laptop".into(), network: "Tailscale".into() }) }));
    greeter.heard(Msg::Heard(Event::Sessions { sessions: vec![session("olo")] }));
    greeter.heard(Msg::Heard(Event::Authenticated { by: Way::Password }));
    let mut line = String::new();
    BufReader::new(&daemon).read_line(&mut line).unwrap();
    assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), Request::Start { session: "olo".into() });
    let kept: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&last_path).unwrap()).unwrap();
    assert_eq!(kept["session"], "gnome", "the remote sign-in replaced the session remembered");
    // The device gone, the whole list again: the remembered one chosen.
    greeter.heard(Msg::Heard(Event::Remote { device: None }));
    greeter.heard(Msg::Heard(Event::Sessions { sessions: vec![session("olo"), session("gnome")] }));
    assert_eq!(greeter.session, 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The last login's layout comes back between a password and the next: under
/// one that was begun by the time app_server is asked, or is being checked,
/// never, and app_server isn't asked again and again meanwhile, whichever
/// display the panel goes to. The person's own choice comes under one too.
/// The field takes nothing while the layout changes, on whichever display the
/// panel is, and has the keyboard and what was in it again once the row says
/// which is in use: half a password was typed on each layout. If app_server
/// doesn't say, or the panel doesn't answer, the field is given back. No
/// layout is shown as the one in use then, and every one can be chosen, the
/// last one shown too. One that couldn't be loaded is loaded when it is
/// chosen again. Why a password was refused goes with the panel to another
/// display, and stays until the person types: the field that was emptied
/// behind it took that away.
#[test]
fn a_password_is_typed_on_one_layout() {
    use olo_kit::{KeyDownEvent, Keystroke, MouseButton, lint, menu::choose_shown};
    use olo_protocol::{KeyboardLayouts, Reply, Request, SOCKET_ENV};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let home = tempfile::tempdir().unwrap();
    let ran = lint::own_program_with("a_password_is_typed_on_one_layout", |command| {
        command.env(SOCKET_ENV, home.path().join("app_server.sock")).env("HOME", home.path()).env("XDG_STATE_HOME", home.path().join("state"));
    });
    if ran.is_some() {
        return;
    }
    // A stand-in for app_server, which answers when the test says. (The kit
    // asks it for the look before the window is drawn, and to be told of
    // changes: those are hung up on.)
    let listener = std::os::unix::net::UnixListener::bind(std::env::var_os(SOCKET_ENV).unwrap()).unwrap();
    let (heard, hears) = mpsc::channel();
    let drawn = Arc::new(AtomicBool::new(false));
    let answers_now = drawn.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let mut answers = stream.try_clone().unwrap();
            let mut requests = BufReader::new(stream).lines().map_while(Result::ok).map(|line| serde_json::from_str::<Request>(&line).unwrap()).peekable();
            if !matches!(requests.peek(), Some(Request::GetSettings)) || !answers_now.load(Ordering::SeqCst) {
                continue;
            }
            for request in requests {
                let (answer, answered) = mpsc::channel::<Reply>();
                let _ = heard.send(Some((request, answer)));
                let Ok(reply) = answered.recv() else { break };
                let _ = writeln!(answers, "{}", serde_json::to_string(&reply).unwrap());
            }
            let _ = heard.send(None);
        }
    });
    let asked = || hears.recv_timeout(lint::HANG_GUARD).expect("app_server is asked");
    let layouts = |in_use: &str| {
        Reply::KeyboardLayouts(KeyboardLayouts {
            login: ["de", "fr"].map(|layout| olo_protocol::ComputerLayout { layout: layout.into(), variant: String::new(), loads: true, latin: true }).into(),
            in_use: (in_use.into(), String::new()),
            ..Default::default()
        })
    };
    // app_server has `layout` in its settings, and is asked for another.
    let settings = |layout: &str| {
        let Some((Request::GetSettings, answer)) = asked() else { panic!("the settings first") };
        let keyboard = olo_protocol::KeyboardSettings { layout: layout.into(), layout_from_computer: Some(false), ..Default::default() };
        answer.send(Reply::Settings { settings: olo_protocol::Settings { keyboard, ..Default::default() } }).unwrap();
    };
    let changes = |to: &str| {
        let Some((Request::SetSettings { settings }, answer)) = asked() else { panic!("then {to}") };
        assert_eq!(settings.keyboard.layout, to);
        answer
    };
    let in_use = || {
        let Some((Request::KeyboardLayouts, answer)) = asked() else { panic!("then which is in use") };
        answer
    };

    // (The first two windows and each the panel comes to later, and each time
    // the field is to be held.)
    let (opened, opens) = mpsc::channel();
    let (holding, holds) = mpsc::channel();
    let _ended = lint::program_that_ends(move |app| {
        let screens = ["DP-1", "DP-2"].map(|name| (Some(name.to_owned()), 0, open_screen([0; 3], Some(name.into()), name == "DP-1")));
        for (.., window) in &screens {
            opened.send(window.clone()).unwrap();
        }
        let mut greeter = Greeter {
            to_daemon: None,
            users: vec![User { name: "sam".into(), full_name: "Sam Example".into(), picture: None }],
            chosen: Some(0),
            sessions: vec![],
            session: 0,
            keyboard: Keyboard::default(),
            held: false,
            refused: false,
            asking: true,
            checking: false,
            note: None,
            entering: false,
            last: Last { keyboard: Some(("fr".to_owned(), String::new()).into()), ..Last::default() },
            last_path: home.path().join("greeter.json"),
            desktop: [0; 3],
            screens: screens.into(),
            order: Vec::new(),
            remote: None,
        };
        greeter.tell_screens();
        olo_kit::message_handler(app, move |m, _| {
            let m = *m.downcast::<Msg>().unwrap();
            let (displays, hold) = (matches!(m, Msg::Displays), matches!(m, Msg::Hold(_)));
            if displays {
                // (The one it is on is gone.)
                greeter.screens[0].0 = Some("DP-1".into());
            }
            greeter.heard(m);
            if displays {
                opened.send(greeter.screens[0].2.clone()).unwrap();
            }
            if hold {
                holding.send(()).unwrap();
            }
        });
    });
    let [window, other] = [(); 2].map(|()| opens.recv_timeout(lint::HANG_GUARD).unwrap());
    // What is in the field after `key`, and the layout the row shows.
    let press = |window: &WindowHandle<Screen>, key: &str, types: Option<&str>| {
        let keystroke = Keystroke { key: key.into(), key_char: types.map(str::to_owned), ..Default::default() };
        let (tx, rx) = mpsc::channel();
        window.update(move |_, cx| tx.send(cx.headless_key_event(KeyDownEvent { keystroke, is_held: false })).unwrap());
        rx.recv_timeout(lint::HANG_GUARD).unwrap().recv_timeout(lint::HANG_GUARD).expect("the window takes the key");
        let (tx, rx) = mpsc::channel();
        window.update(move |screen, cx| {
            let text = screen.field.as_ref().unwrap().read(cx).text().to_owned();
            tx.send((text, screen.shown.keyboard.1)).unwrap();
        });
        rx.recv_timeout(lint::HANG_GUARD).unwrap()
    };
    let takes = |window: &WindowHandle<Screen>, what: &str| {
        lint::until_drawn(window, what, |screen, cx| screen.field.as_ref().is_some_and(|f| f.read(cx).enabled() && f.is_focused(cx)));
        lint::drawn(window, |_| ());
    };
    let proxy = olo_kit::proxy();
    let asks = || Msg::Heard(Event::Prompt { by: Way::Password, kind: PromptKind::Secret, text: "Password:".into() });

    takes(&window, "a field that takes the password");
    drawn.store(true, Ordering::SeqCst);
    let read = || {
        let Reply::KeyboardLayouts(german) = layouts("de") else { unreachable!() };
        proxy.send(Msg::Keyboard(Keyboard::of(&german, Box::new(|l| format!("{l:?}")))));
    };
    read();
    let Some((Request::GetSettings, answer)) = asked() else { panic!("the settings first") };
    assert_eq!(press(&window, "a", Some("a")), ("a".into(), 0));
    answer.send(Reply::Settings { settings: Default::default() }).unwrap();
    assert!(asked().is_none(), "French under a password begun on German");
    let hang = |window: &WindowHandle<Screen>| {
        let (hangs, until) = mpsc::channel::<()>();
        window.update(move |_, _| {
            let _ = until.recv();
        });
        hangs
    };
    let panel_to = |display: &str| proxy.send(Msg::Order(vec![display.into()]));
    let left = |window: &WindowHandle<Screen>| lint::until_drawn(window, "a display without the panel", |screen, _| !screen.shown.panel);
    // Nothing is under way: what the person chooses next is what app_server
    // is asked for next. (That is French, which it can't load.)
    let came = |panel: &WindowHandle<Screen>| lint::until_drawn(panel, "what the change came to", |screen, _| !screen.shown.held);
    let quiet = |panel: &WindowHandle<Screen>| {
        came(panel);
        proxy.send(Msg::Layout(1));
        settings("us");
        changes("fr").send(Reply::Ok).unwrap();
        in_use().send(layouts("de")).unwrap();
        assert!(asked().is_none());
        came(panel);
        read();
    };
    // The panel goes to another display, where one is begun before the first
    // display says that its field is empty.
    let hangs = hang(&window);
    panel_to("DP-2");
    takes(&other, "the field on another display");
    assert_eq!(press(&other, "b", Some("b")), ("b".into(), 0));
    drop(hangs);
    left(&window);
    settings("us");
    assert!(asked().is_none(), "French under a password begun on another display");
    quiet(&other);
    takes(&other, "the field again");
    // Begun once more before the answer, and sent.
    assert_eq!(press(&other, "backspace", None), ("".into(), 0));
    let Some((Request::GetSettings, answer)) = asked() else { panic!("the settings first") };
    assert_eq!(press(&other, "b", Some("b")), ("b".into(), 0));
    assert_eq!(press(&other, "enter", None), ("".into(), 0));
    answer.send(Reply::Settings { settings: Default::default() }).unwrap();
    assert!(asked().is_none(), "French under a password that is being checked");
    // The panel goes back, and that field is empty too.
    panel_to("DP-1");
    left(&other);
    quiet(&window);

    // It is refused, and nothing is typed any more.
    proxy.send(Msg::Heard(Event::Failed { by: Way::Password, reason: "Authentication failure".into() }));
    settings("us");
    let answer = changes("fr");
    proxy.send(asks());
    lint::until_drawn(&window, "the question", |screen, _| screen.shown.asking);
    assert_eq!(press(&window, "b", Some("b")), ("".into(), 0), "typed on German still");
    // The panel goes to the other display and back before this one has emptied
    // its field, and there again. It says why all the while.
    let refusal = |window: &WindowHandle<Screen>| lint::drawn(window, |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == "Incorrect password")));
    let has = |window: &WindowHandle<Screen>| lint::until_drawn(window, "the display with the panel", |screen, _| screen.shown.panel);
    let hangs = hang(&window);
    panel_to("DP-2");
    has(&other);
    panel_to("DP-1");
    left(&other);
    drop(hangs);
    has(&window);
    panel_to("DP-2");
    has(&other);
    assert!(refusal(&other), "emptied behind the panel");
    panel_to("DP-1");
    left(&other);
    // (The display with the panel is unplugged.)
    proxy.send(Msg::Displays);
    let window = opens.recv_timeout(lint::HANG_GUARD).unwrap();
    lint::until_drawn(&window, "the panel on another display", |screen, _| screen.shown.asking);
    lint::drawn(&window, |_| ());
    assert_eq!(press(&window, "b", Some("b")), ("".into(), 0), "typed on German still");
    answer.send(Reply::Ok).unwrap();
    // It never says which is in use.
    let unanswered = in_use();
    assert_eq!(press(&window, "c", Some("c")), ("".into(), 0), "nobody knows on which");
    takes(&window, "the field again");
    assert!(refusal(&window), "nothing was typed yet");
    assert_eq!(press(&window, "d", Some("d")), ("d".into(), NONE_CHOSEN));
    lint::until_drawn(&window, "the panel once the person types", |screen, _| !screen.shown.error);
    assert!(!refusal(&window));
    let says = |window: &WindowHandle<Screen>| lint::drawn(window, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "ComboBox").and_then(|n| n.value).map(|value| value.to_string()));
    assert_eq!(says(&window).as_deref(), Some("Unknown"));
    assert_eq!(press(&window, "backspace", None), ("".into(), NONE_CHOSEN));
    drop(unanswered);
    assert!(asked().is_none());

    // The person chooses in the menu: German, which was shown before. (The
    // empty field asked for nothing.) It covers the display.
    window.update(|_, cx| cx.resize_window(size(px(1280.0), px(800.0))));
    lint::until_drawn(&window, "the display's size", |_, cx| cx.viewport_size().width == px(1280.0));
    let choose = |window: &WindowHandle<Screen>, row: &'static str| {
        let field = lint::drawn(window, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "ComboBox").expect("the menu").bounds.center());
        let (tx, rx) = mpsc::channel();
        window.update(move |_, cx| tx.send([true, false].map(|down| cx.headless_button(field, MouseButton::Left, down))).unwrap());
        for taken in rx.recv_timeout(lint::HANG_GUARD).unwrap() {
            taken.recv_timeout(lint::HANG_GUARD).expect("the window takes the click");
        }
        assert!(lint::drawn(window, |cx| choose_shown(cx, row)), "the menu isn't open");
    };
    choose(&window, "0");
    settings("us");
    let answer = changes("de");
    assert_eq!(press(&window, "x", Some("x")), ("".into(), NONE_CHOSEN), "it changes");
    answer.send(Reply::Ok).unwrap();
    let answer = in_use();
    assert_eq!(press(&window, "x", Some("x")), ("".into(), NONE_CHOSEN), "it has changed, and the row doesn't say so");
    answer.send(layouts("de")).unwrap();
    lint::until_drawn(&window, "German in the row", |screen, _| screen.shown.keyboard.1 == 0);
    lint::drawn(&window, |_| ());
    assert_eq!(press(&window, "a", Some("a")), ("a".into(), 0), "without a click");
    assert!(asked().is_none());

    // Then French with a password begun. app_server was to have it, and
    // couldn't load it. And German again, before French is there.
    choose(&window, "1");
    settings("fr");
    let Some((Request::LoadKeyboardLayout, answer)) = asked() else { panic!("then French again") };
    assert_eq!(press(&window, "x", Some("x")), ("a".into(), 0), "it changes");
    proxy.send(Msg::Layout(0));
    answer.send(Reply::Ok).unwrap();
    let answer = in_use();
    assert_eq!(press(&window, "x", Some("x")), ("a".into(), 0), "the row says German still");
    answer.send(layouts("fr")).unwrap();
    assert!(asked().is_none());
    settings("fr");
    let answer = changes("de");
    assert_eq!(press(&window, "x", Some("x")), ("a".into(), 1), "it changes back");
    answer.send(Reply::Ok).unwrap();
    in_use().send(layouts("de")).unwrap();
    lint::until_drawn(&window, "German in the row", |screen, _| screen.shown.keyboard.1 == 0);
    lint::drawn(&window, |_| ());
    assert_eq!(press(&window, "b", Some("b")), ("ab".into(), 0), "without a click");
    assert!(asked().is_none());

    // The panel's window hangs, and is on a display that goes. The next has
    // no password in it, and waits no longer than for app_server.
    while holds.try_recv().is_ok() {}
    let hangs = hang(&window);
    proxy.send(Msg::Layout(1));
    settings("de");
    holds.recv_timeout(lint::HANG_GUARD).unwrap();
    proxy.send(Msg::Displays);
    let next = opens.recv_timeout(lint::HANG_GUARD).unwrap();
    takes(&next, "the field on another display");
    assert_eq!(press(&next, "e", Some("e")), ("e".into(), 0));
    assert!(asked().is_none(), "French though the panel didn't answer");
    drop(hangs);

    // That display goes too, with a password begun. The next has none, so
    // the last login's layout comes, now and the next time, whatever the
    // window that went says still.
    read();
    proxy.send(Msg::Displays);
    let last = opens.recv_timeout(lint::HANG_GUARD).unwrap();
    let french = || {
        settings("de");
        changes("fr").send(Reply::Ok).unwrap();
        in_use().send(layouts("fr")).unwrap();
        assert!(asked().is_none());
        lint::until_drawn(&last, "French in the row", |screen, _| screen.shown.keyboard.1 == 1 && !screen.shown.held);
    };
    french();
    let went = next.id().as_u64();
    proxy.send(Msg::Typed(went, true));
    read();
    french();
    proxy.send(Msg::Held(went, Hold { again: true, answer: mpsc::channel().0 }, false));
    read();
    french();
}
