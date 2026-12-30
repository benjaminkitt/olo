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
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    cell::RefCell,
    io::{self, BufRead, BufReader},
    os::unix::net::UnixStream,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use olo_greet::{AnswerText, Event, Power, PromptKind, Request, Session, User, Way, remote::RemoteDevice};
use olo_kit::{
    Bounds, Child, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, LayerKeyboard, LayerShellLayer, ParentElement as _, SharedString, Styled as _, View, WindowHandle,
    WindowOptions, canvas, div, icons, metrics as m, point, px, size, style, theme,
    widgets::{Button, MenuField, NONE_CHOSEN, TextControl, TextField, TextFieldEvent, line_up, text_field},
};
use olo_system::{auth, unanswered};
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
/// The panel and what is under it stand this far below the middle.
const BELOW_CENTRE: f32 = 40.0;
/// The power buttons' place over the screen's bottom edge, and the least
/// there is between them and what is under a panel that grew.
const POWER_INSET: f32 = m::WINDOW_INSET * 2.0;
const ABOVE_POWER: f32 = 16.0;
/// How long after PAM refused a login before it asked for anything (no
/// rules for olo-login, nobody let in as the computer goes down) another
/// is begun, at first and at most (doubling each time in between).
const AGAIN: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));

enum Msg {
    Connected(Writer),
    TooLong(Refused),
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
    /// The panel says: this was entered, for what the field was for then
    /// ([`Shown::turn`]).
    Submit(u64, AnswerText),
    /// The panel says: a key was pressed.
    Key,
    /// The panel says: Escape was pressed.
    Back,
    /// PAM's question has waited for as long as it may.
    Unanswered,
    /// Begin again, if this login (its number) is still the last begun.
    Again(u64),
    /// The panel in this window says: the person changed the field's text.
    /// Whether there is `any`, and whether they have had the time to `read` a
    /// refusal that shows.
    Typed {
        from: u64,
        any: bool,
        read: bool,
    },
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

/// The daemon can be an earlier version until the next boot. Translate
/// its own refusals and leave unfamiliar replies and PAM's words intact.
fn refusal(why: String) -> String {
    if let Some(user) = why.strip_prefix("Only ").and_then(|s| s.strip_suffix(" can sign in while a device is connected.")) {
        return olo_kit::tr!("Only {} can sign in while a device is connected.", user);
    }
    if let Some(session) = why.strip_prefix("there's no session called ") {
        return olo_kit::tr!("There’s no session named “{}”.", session);
    }
    if let Some(user) = why.strip_suffix(" has no account") {
        return olo_kit::tr!("There’s no account for “{}”.", user);
    }
    if let Some((program, status)) = why.strip_suffix(')').and_then(|s| s.split_once(" ended ("))
        && matches!(program, "olo-login" | "olo-session")
    {
        return olo_kit::tr!("{} ended ({})", program, status);
    }
    match why.as_str() {
        "Only Olo's session can start while a device is connected." => olo_kit::tr!("Only an Olo session can start while a device is connected.").into(),
        "nobody is logged in yet" => olo_kit::tr!("No one has signed in yet.").into(),
        _ => why,
    }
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
    to_daemon: Option<Writer>,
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
    /// The password was answered, and the field takes the next one until a
    /// login asks for something (people type on during a check, and what they
    /// typed was lost).
    ahead: bool,
    /// There is text in the field.
    typed: bool,
    /// Counts what the field has been for ([`Shown::turn`]).
    turn: u64,
    /// The login under way has had an answer, and one to a question that
    /// isn't the password's.
    answered: bool,
    questioned: bool,
    /// How long its question has waited, once it has had an answer.
    wait: Option<unanswered::Wait>,
    /// The `failure` is a wrong password, and nothing else was said.
    only_wrong: bool,
    /// What went wrong last (a refusal, a session that didn't start), and
    /// whether that was a wrong password. It shows till the person types or
    /// chooses who logs in. The next login begins by itself meanwhile, and
    /// nothing it says takes this away.
    failure: Option<(String, bool)>,
    /// What the login under way last said (and whether it's something
    /// wrong).
    note: Option<(String, bool)>,
    /// What it asks for, where that isn't the password, and whether the
    /// answer is shown as it is typed. The field is for that answer till the
    /// login asks for something else or another login begins.
    question: Option<(String, bool)>,
    /// Why PAM would refuse this login, in its modules' own words, and
    /// whether they are an error: their errors since it began or was
    /// answered, else their notices from before the question (a lockout's,
    /// which says in a second one when to try again).
    said: Option<(String, bool)>,
    /// The lockout's among them, without a banner before or after it.
    lockout: Option<String>,
    /// The current login number. A retry starts a new login.
    begun: u64,
    /// Consecutive refusals before the first question.
    refusals: u32,
    /// Another login is to begin after this long ([`Msg::Again`]).
    /// `waiting` is false again once the last one asks for something or
    /// lets the person in after all.
    again: Option<Duration>,
    waiting: bool,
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
    /// Before the daemon has said anything.
    fn new(last: Last, last_path: PathBuf, desktop: [u8; 3]) -> Greeter {
        Greeter {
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
            ahead: false,
            typed: false,
            turn: 0,
            answered: false,
            questioned: false,
            wait: None,
            only_wrong: false,
            failure: None,
            note: None,
            question: None,
            said: None,
            lockout: None,
            begun: 0,
            refusals: 0,
            again: None,
            waiting: false,
            entering: false,
            last,
            last_path,
            desktop,
            screens: Vec::new(),
            order: Vec::new(),
            remote: None,
        }
    }

    fn ask(&mut self, request: Request) -> bool {
        let Some(writer) = &self.to_daemon else { return false };
        let answer = matches!(request, Request::Answer { .. }).then_some((self.answered, self.questioned));
        let refused = Refused { login: self.begun, answer };
        if writer.queue.try_send((request, refused)).is_err() {
            // Losing a Begin or Cancel would leave later replies attached to
            // the wrong login. Close the connection if its queue fills.
            self.disconnected(olo_kit::tr!("its connection ended").to_owned());
            return false;
        }
        true
    }

    fn disconnected(&mut self, why: String) {
        self.to_daemon = None;
        self.forget();
        self.leave();
        self.failure = Some((olo_kit::tr!("The login service isn’t answering ({})", why), false));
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

    /// `i` chosen: every way in begins for them, with nothing typed.
    fn choose(&mut self, i: usize) {
        self.forget();
        self.begin(i);
    }

    /// What was typed goes, and the field takes nothing till it's asked for.
    fn forget(&mut self) {
        (self.ahead, self.typed) = (false, false);
        self.to_panel(ScreenMsg::Forget);
    }

    fn begin(&mut self, i: usize) {
        let Some(name) = self.users.get(i).map(|u| u.name.clone()) else { return };
        self.chosen = Some(i);
        self.leave();
        self.ask(Request::Begin { user: name, login: Some(self.begun) });
    }

    /// The login under way is over, with what it asked and what was said of
    /// it. Nothing is asked until the next one does.
    fn leave(&mut self) {
        // A change of device also retires the old number, even if the
        // new list of people has yet to arrive.
        self.begun += 1;
        self.again = None;
        self.waiting = false;
        self.asking = false;
        self.checking = false;
        self.turn += 1;
        (self.answered, self.questioned) = (false, false);
        self.entering = false;
        self.failure = None;
        self.note = None;
        self.question = None;
        (self.said, self.lockout) = (None, None);
        self.stop_waiting();
        let change = self.keyboard.typing(self.typed);
        self.type_with(change);
    }

    fn stop_waiting(&self) {
        if let Some(wait) = &self.wait {
            wait.stop();
        }
    }

    /// The person has given an answer and isn't giving the next. (A login
    /// that has had none asks for as long as it takes. If its first question
    /// is a code's, beginning again would send a code each time.)
    fn left_waiting(&self) -> bool {
        self.asking && self.answered
    }

    /// Back to the start of this person's login.
    fn go_back(&mut self) {
        if let Some(i) = self.chosen.filter(|_| self.left_waiting()) {
            self.choose(i);
        }
    }

    /// Its question may have waited too long already, with nobody told of it
    /// yet: the computer has slept.
    fn check_waiting(&mut self) {
        if self.wait.as_ref().is_some_and(unanswered::Wait::is_over) {
            self.go_back();
        }
    }

    /// This login came to nothing: show the `failure` (and whether it was a
    /// `wrong` password) and begin another for the same person, every way of
    /// signing in from its start. That one begins at once where the person
    /// had answered. Otherwise PAM may end it as fast as this one, so the
    /// greeter waits first (without the wait it began 135 a second, with a
    /// process each).
    fn begin_again(&mut self, failure: String, wrong: bool) {
        if self.checking {
            if let Some(i) = self.chosen {
                self.begin(i);
            }
            self.checking = false;
        } else {
            self.forget();
            let change = self.keyboard.typing(false);
            self.type_with(change);
            self.stop_waiting();
            self.asking = false;
            self.entering = false;
            self.note = None;
            self.again = Some((AGAIN.0 * (1 << self.refusals.min(5))).min(AGAIN.1));
            self.waiting = true;
            self.refusals += 1;
        }
        self.failure = Some((failure, wrong));
    }

    /// The person is in and there is no session for them: why, and which
    /// there are by now.
    fn no_session(&mut self, why: String) {
        self.begin_again(why, false);
        self.ask(Request::Sessions);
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

    fn submit(&mut self, turn: u64, password: AnswerText) {
        if !self.asking || self.checking || turn != self.turn {
            return;
        }
        if !self.ask(Request::Answer { login: Some(self.begun), text: Some(password) }) {
            return;
        }
        self.checking = true;
        self.asking = false;
        self.ahead = self.question.is_none();
        self.typed = false;
        self.answered = true;
        // ("LDAP Password:" is asked as a question is, and is the password's
        // all the same.)
        self.questioned |= self.question.as_ref().is_some_and(|(question, shown)| *shown || !auth::names_password(question));
        self.stop_waiting();
        self.failure = None;
        self.note = None;
        (self.said, self.lockout) = (None, None);
        // (Until it is refused.)
        self.keyboard.typing(true);
    }

    fn heard(&mut self, msg: Msg) {
        let panel = self.panel();
        match msg {
            Msg::Connected(writer) => self.to_daemon = Some(writer),
            Msg::TooLong(Refused { login, answer }) => {
                if login != self.begun || self.to_daemon.is_none() {
                    return;
                }
                if let Some((answered, questioned)) = answer {
                    // The daemon still waits for this question's answer.
                    self.checking = false;
                    self.asking = true;
                    self.ahead = false;
                    self.turn += 1;
                    (self.answered, self.questioned) = (answered, questioned);
                    if self.answered {
                        self.begin_waiting();
                    }
                    let change = self.keyboard.typing(self.typed);
                    self.type_with(change);
                }
                self.failure = Some((olo_kit::tr!("The sign-in message was too long.").to_owned(), false));
            }
            Msg::Heard(event) if event.login().is_some_and(|login| login != self.begun) => return,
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
            Msg::Heard(Event::Prompt { by, kind, text, .. }) => match (by, kind) {
                (Way::Password, PromptKind::Secret | PromptKind::Visible) => {
                    self.asking = true;
                    self.checking = false;
                    self.ahead = false;
                    self.turn += 1;
                    if self.answered {
                        self.begin_waiting();
                    }
                    self.refusals = 0;
                    // (A refusal that was on its way as the person chose
                    // someone else had another login wait to begin.)
                    self.waiting = false;
                    // ("Password:" is what the field says, and a question
                    // without words is taken for it. Anything else is shown.)
                    let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
                    let text = lines.join("\n");
                    self.question = (!text.is_empty() && !text.trim_end_matches(':').eq_ignore_ascii_case("password")).then_some((text, kind == PromptKind::Visible));
                }
                (_, kind) => {
                    let (text, error) = (text.trim(), kind == PromptKind::Error);
                    let before = !self.asking && !self.checking;
                    // (Some modules send empty messages.)
                    if !text.is_empty() {
                        match &mut self.lockout {
                            _ if error || !before => {}
                            None => self.lockout = auth::says_locked(text).then(|| text.to_owned()),
                            Some(lockout) if auth::says_when_unlocked(text) => *lockout = format!("{lockout} {text}"),
                            Some(_) => {}
                        }
                        if error || before {
                            match &mut self.said {
                                Some((said, was)) if *was == error => *said = format!("{said} {text}"),
                                Some((_, true)) => {}
                                _ => self.said = Some((text.to_owned(), error)),
                            }
                            self.note = self.said.clone();
                        } else {
                            self.note = Some((text.to_owned(), false));
                        }
                    }
                }
            },
            Msg::Heard(Event::Failed { by: Way::Password, reason, wrong, .. }) => {
                // (Nothing else was said, with the refusal or since the
                // password was typed: the person hasn't had the time to read
                // it.)
                let only_wrong = wrong == Some(true) && !self.questioned && self.said.is_none() && self.note.is_none();
                // (A daemon of an earlier build doesn't say. The greeter
                // takes any password it refused for a wrong one, as it did
                // before, but sends no other by itself.)
                let wrong = wrong.unwrap_or(self.checking);
                self.refused |= wrong;
                if wrong || self.questioned {
                    self.to_panel(ScreenMsg::Shake);
                }
                // (Where the person answered more than the password, PAM
                // doesn't say what was wrong.)
                let failure = if wrong && !self.questioned {
                    olo_kit::tr!("Incorrect password").to_owned()
                } else {
                    // (A lockout's notices are the reason by now. Any other
                    // notice is a banner, which doesn't say why.)
                    let said = self.said.take().filter(|(_, error)| *error);
                    let detail = match said {
                        Some((said, _)) => said,
                        None if reason == "the login was given up" => olo_kit::tr!("Canceled").into(),
                        None => reason.strip_prefix("the login couldn't start: ").unwrap_or(&reason).to_owned(),
                    };
                    format!("{}\n{detail}", olo_kit::tr!("Can’t sign in"))
                };
                self.begin_again(failure, wrong);
                self.only_wrong = only_wrong;
            }
            Msg::Again(login) => {
                if let Some(i) = self.chosen.filter(|_| self.waiting && login == self.begun) {
                    let failure = self.failure.take();
                    self.choose(i);
                    self.failure = failure;
                }
            }
            Msg::Heard(Event::Authenticated { .. }) => {
                self.forget();
                self.entering = true;
                self.waiting = false;
                self.failure = None;
                self.note = Some((olo_kit::tr!("Welcome").to_owned(), false));
                let session = self.sessions.get(self.session).map(|s| s.id.clone());
                self.last.user = self.user().map(|u| u.name.clone());
                // Remote Desktop offers only Olo and may use a different
                // keyboard. Keep both choices for the next local sign-in.
                if self.remote.is_none() {
                    self.last.session = session.clone();
                    if let Some(layout) = self.keyboard.choice() {
                        self.last.keyboard = Some(layout.clone());
                    }
                }
                olo_kit::store::save_private(self.last_path.clone(), &self.last);
                match session {
                    Some(id) => {
                        self.ask(Request::Start { session: id, login: Some(self.begun) });
                    }
                    None => self.no_session(olo_kit::tr!("There’s no session to start").to_owned()),
                }
            }
            // Theirs starts as ours ends.
            Msg::Heard(Event::Started) => olo_kit::quit(),
            // (The person is signed in but the daemon refused the session.
            // That login can't be used again, and the field takes nothing
            // until another begins.)
            Msg::Heard(Event::Error { reason, .. }) if self.entering => self.no_session(refusal(reason)),
            // (The session the last greeter asked for didn't start. The
            // daemon tells this one, which it started in its place.)
            Msg::Heard(Event::Error { cause: Some(cause), .. }) => self.failure = Some((format!("{}\n{}", olo_kit::tr!("The session couldn’t start"), refusal(cause)), false)),
            Msg::Heard(Event::Error { reason, .. }) => self.failure = Some((refusal(reason), false)),
            Msg::Heard(Event::Remote { device }) => {
                // (What was typed is no business of whoever is there now, nor
                // is what the last one was asked. Their login begins with the
                // people who may sign in now, which the daemon says next.)
                if self.remote != device {
                    self.forget();
                    self.leave();
                }
                self.remote = device;
            }
            Msg::Gone(why) => self.disconnected(why),
            Msg::Choose(i) => {
                self.refusals = 0;
                self.choose(i);
            }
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
            Msg::Submit(turn, password) => {
                self.check_waiting();
                self.submit(turn, password);
            }
            Msg::Key => {
                self.check_waiting();
                if let Some(wait) = self.wait.as_ref().filter(|_| self.left_waiting()) {
                    wait.begin();
                }
            }
            Msg::Back => self.go_back(),
            // (A key may have come since.)
            Msg::Unanswered => {
                if let Some(wait) = &self.wait {
                    wait.woken();
                }
                self.check_waiting();
            }
            Msg::Typed { from, any, read } => {
                if panel == Some(from) {
                    self.typed = any;
                    let change = self.keyboard.typing(any || self.checking);
                    self.type_with(change);
                    // (What the next login said goes too: it was under the
                    // failure, or hidden by it.)
                    if read && (self.failure.take().is_some() || self.note.as_ref().is_some_and(|(_, error)| *error)) {
                        self.note = None;
                    }
                }
            }
            // (The panel may be back there by now. What went wrong is still to
            // be read: the person has typed nothing since.)
            Msg::Emptied(from) => {
                if panel == Some(from) {
                    self.typed = false;
                    let change = self.keyboard.typing(self.checking);
                    self.type_with(change);
                }
            }
            Msg::Power(action) => {
                self.ask(Request::Power { action });
            }
            Msg::Displays => self.sync_screens(),
            Msg::Order(order) => self.order = order,
        }
        // Another window has the panel, as displays come and go: the field is
        // empty there, and what was typed is gone with the one before. (A
        // password from that one may be being checked.)
        // An answer on its way from there comes too late.
        if self.panel() != panel {
            self.turn += 1;
            self.typed = false;
            let change = self.keyboard.typing(self.checking);
            self.type_with(change);
        }
        self.tell_screens();
    }

    /// What shows under the field, over what the login asks for (nothing,
    /// where that question is all there is to say).
    fn note(&self) -> (String, bool) {
        if let Some((failure, wrong)) = &self.failure {
            // (A wrong password may have locked the account, which the next
            // login says before it asks for one.)
            let under = self.said.as_ref().filter(|_| *wrong).map(|(said, error)| self.lockout.as_ref().filter(|_| !error).unwrap_or(said));
            return (under.map_or_else(|| failure.clone(), |said| format!("{failure}\n{said}")), true);
        }
        if let Some(n) = &self.note {
            return n.clone();
        }
        if self.checking {
            return (olo_kit::tr!("Checking…").to_owned(), false);
        }
        if self.to_daemon.is_none() {
            return (olo_kit::tr!("Connecting to the login service…").to_owned(), false);
        }
        if self.asked().is_some() {
            return (String::new(), false);
        }
        (olo_kit::tr!("Enter your password").to_owned(), false)
    }

    /// The question that waits for an answer, where it isn't the password's.
    fn asked(&self) -> Option<&str> {
        self.question.as_ref().filter(|_| self.asking).map(|(question, _)| question.as_str())
    }

    /// The wait for an answer begins ([`Msg::Unanswered`] ends it).
    fn begin_waiting(&mut self) {
        let wait = self.wait.get_or_insert_with(|| {
            let proxy = olo_kit::proxy();
            unanswered::wait(move || proxy.send(Msg::Unanswered))
        });
        wait.begin();
    }

    /// Whether a password entered during the last check may be sent.
    fn again(&self) -> Again {
        let only_wrong = self.only_wrong && matches!(self.failure, Some((_, true)));
        match self.asking {
            _ if !only_wrong || self.said.is_some() || self.note.is_some() || self.question.is_some() => Again::No,
            true => Again::Now,
            false => Again::Wait,
        }
    }

    /// What the window with the panel shows now.
    fn shown(&self) -> Shown {
        let (note, error) = self.note();
        Shown {
            panel: true,
            users: self.users.clone(),
            chosen: self.chosen,
            sessions: self.sessions.iter().map(|s| s.name.clone().into()).collect(),
            session: self.session,
            keyboard: self.keyboard.shown(self.refused),
            note,
            error,
            question: self.asked().unwrap_or_default().to_owned(),
            answers: self.question.clone(),
            asking: self.asking && !self.checking,
            ahead: self.ahead,
            turn: self.turn,
            again: self.again(),
            remote: self.remote.as_ref().map(|d| connected_from(d).into()),
            held: self.held,
        }
    }

    /// Every window is told what it shows now: the panel's, the panel;
    /// the rest, that they have none. (A window told what it shows
    /// already draws nothing again.)
    fn tell_screens(&self) {
        let panel = self.shown();
        let at = self.panel_at();
        for (i, (_, _, window)) in self.screens.iter().enumerate() {
            let shown = if Some(i) == at { panel.clone() } else { Shown::default() };
            window.messenger().send(ScreenMsg::Shown(Box::new(shown)));
        }
    }
}

/// Whether a password entered while the last one was checked goes on to the
/// next login: only where that was a wrong password and nothing else was said
/// (a lockout is there to read).
#[derive(Clone, Copy, Default, PartialEq)]
enum Again {
    #[default]
    No,
    /// Once that login asks for it, if it says nothing first.
    Wait,
    Now,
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
    /// What the login asks for, under the note (empty: the password, or
    /// nothing now).
    question: String,
    /// What the field is for, as [`Greeter::question`]. It stays so while
    /// the answer is checked.
    answers: Option<(String, bool)>,
    /// Something is asked: the field takes an answer.
    asking: bool,
    /// Or the next password, while the last is checked ([`Greeter::ahead`]).
    ahead: bool,
    /// Which answer the field is for, by its number: an answer for another
    /// one isn't taken.
    turn: u64,
    again: Again,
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
    /// Return was pressed during a check, when the field's text had been
    /// written this often (`TextField::written`).
    entered: Option<u64>,
    /// The answer it sent last, by its number ([`Shown::turn`]).
    sent: Option<u64>,
    /// There was text in the field as the refusal that shows came: the
    /// person was typing, and hasn't had the time to read it.
    unread: bool,
    shake: Option<Instant>,
}

impl Screen {
    /// A display's window; `keyboard`: it takes the keyboard as it opens
    /// (it is to have the panel).
    fn new(desktop: [u8; 3], keyboard: bool, cx: &mut Cx<Self>) -> Screen {
        let field = text_field(cx, |f| f.name("Password").password(true).hint("Password"));
        field.update(cx, |f, cx| f.set_enabled(false, cx));
        cx.subscribe(&field, |screen: &mut Screen, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => screen.enter(cx),
            TextFieldEvent::Changed => screen.typed(cx),
            _ => {}
        });
        // The clock ticks on the minute.
        cx.after(olo_kit::clock::to_next_minute(), ScreenMsg::Minute);
        Screen { desktop, field: Some(field), shown: Shown { panel: keyboard, ..Shown::default() }, held: false, keyboard, entered: None, sent: None, unread: false, shake: None }
    }

    /// Return was pressed. During a check it is kept, for the password typed
    /// since.
    fn enter(&mut self, cx: &mut Cx<Self>) {
        if self.shown.asking && !self.sent() {
            self.submit(cx);
        } else {
            self.entered = self.field.as_ref().map(|f| f.read(cx)).filter(|f| !f.text().is_empty()).map(TextField::written);
        }
    }

    /// The answer goes to the login, and leaves the field.
    fn submit(&mut self, cx: &mut Cx<Self>) {
        let Some(field) = &self.field else { return };
        let password = AnswerText::from(field.read(cx).text());
        self.empty(cx);
        self.sent = Some(self.shown.turn);
        self.enable(cx);
        olo_kit::proxy().send(Msg::Submit(self.shown.turn, password));
        cx.invalidate();
    }

    /// The login has been sent its answer, and hasn't said so yet.
    fn sent(&self) -> bool {
        self.sent == Some(self.shown.turn)
    }

    fn empty(&mut self, cx: &mut Cx<Self>) {
        (self.entered, self.unread) = (None, false);
        if let Some(field) = &self.field {
            field.update(cx, |f, cx| f.clear_secret(cx));
        }
    }

    /// The field is for another answer than it was. What was typed for the
    /// last one goes first: a password would be there to read in a field
    /// that shows its text.
    fn ask_for(&mut self, cx: &mut Cx<Self>) {
        let any = self.any(cx);
        self.empty(cx);
        let Some(field) = &self.field else { return };
        let (name, hint, shows): (SharedString, _, _) = match &self.shown.answers {
            Some((question, shows)) => (question.clone().into(), "", *shows),
            None => ("Password".into(), "Password", false),
        };
        field.update(cx, |f, cx| {
            f.set_password(!shows, cx);
            f.set_name(name, cx);
            f.set_hint(hint, cx);
        });
        if any {
            olo_kit::proxy().send(Msg::Emptied(cx.window_id().as_u64()));
        }
    }

    fn typed(&mut self, cx: &Cx<Self>) {
        let any = self.any(cx);
        self.unread &= any;
        olo_kit::proxy().send(Msg::Typed { from: cx.window_id().as_u64(), any, read: !self.unread });
    }

    /// Whether there is anything in the field.
    fn any(&self, cx: &Cx<Self>) -> bool {
        self.field.as_ref().is_some_and(|f| !f.read(cx).text().is_empty())
    }

    /// Return is kept, and nothing has changed in the `field` since. (The
    /// screen's own, which it is without while the panel is made round it.)
    fn kept(&self, field: &Child<TextField>, cx: &Cx<Self>) -> bool {
        self.entered == Some(field.read(cx).written())
    }

    /// The field takes an answer while there is a question, and the next
    /// password while one is checked. (While the answer to a question is, it
    /// takes nothing: it may show its text, and the next thing people type
    /// could be their password.)
    fn enable(&self, cx: &mut Cx<Self>) {
        let open = self.shown.ahead || self.shown.asking && !(self.sent() && self.shown.answers.is_some());
        let takes = self.shown.panel && open && !self.held;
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
                let answers = self.shown.answers != shown.answers;
                let failed = shown.error && !self.shown.error;
                self.shown = *shown;
                if answers {
                    self.ask_for(cx);
                }
                // The keyboard goes with the panel.
                if self.keyboard != self.shown.panel {
                    self.keyboard = self.shown.panel;
                    cx.set_layer_keyboard(if self.keyboard { LayerKeyboard::Exclusive } else { LayerKeyboard::None });
                }
                // (A panel gone to another display leaves nothing typed
                // behind.)
                if had_panel && !self.shown.panel {
                    self.empty(cx);
                    olo_kit::proxy().send(Msg::Emptied(cx.window_id().as_u64()));
                }
                if failed {
                    self.unread = self.any(cx);
                }
                self.held = self.shown.held && (self.held || !self.any(cx));
                self.enable(cx);
                if (self.shown.asking || self.shown.error) && !self.sent() && self.shown.again != Again::Wait {
                    let kept = self.field.as_ref().is_some_and(|field| self.kept(field, cx));
                    self.entered = None;
                    if kept && self.shown.again == Again::Now {
                        self.submit(cx);
                    }
                }
            }
            ScreenMsg::Hold(hold) => {
                self.held = !(hold.again && self.any(cx));
                self.enable(cx);
                olo_kit::proxy().send(Msg::Held(cx.window_id().as_u64(), hold, self.held));
            }
            ScreenMsg::Forget => {
                (self.shown.asking, self.shown.ahead) = (false, false);
                self.empty(cx);
                self.enable(cx);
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
                let ink = style::c(olo_theme::readable(p.desktop_text, [r, gr, b, 255], 4.5));
                let x = bounds.center().x;
                let y = bounds.top() + bounds.size.height * 0.22;
                style::label(g, x, y, style::Align::Center, time.clone(), 72.0, style::ui_font(FontWeight::BOLD), ink);
                style::label(g, x, y + px(56.0), style::Align::Center, date.clone(), 20.0, style::ui_font(FontWeight::BOLD), ink);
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
        let mut root = div().relative().size_full().child(backdrop).capture_key_down(cx.listener(key));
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
        let s = cx.scale_factor();
        let picture = user.as_ref().and_then(|u| u.picture.clone());
        let face_key = style::key((user.as_ref().map(|u| (&u.full_name, &u.name)), several));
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
                    style::label(g, text_x, well.top() + px(38.0), style::Align::Left, u.name.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::secondary_text(&p));
                }
            }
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
        // What is under the card, down to the keyboard's row: a device at
        // the login screen, or the session (none while a device is here:
        // Olo's alone).
        let remote = self.shown.remote.clone();
        let has_session = self.shown.sessions.len() > 1 && remote.is_none();
        let mut above = PANEL.1 + m::SPACING;
        let mut column_height = PANEL.1;
        if remote.is_some() {
            above = PANEL.1 + olo_kit::REMOTE_LINE_GAP + olo_kit::REMOTE_LINE_HEIGHT + CHOICES_APART;
            column_height += m::SPACING + olo_kit::REMOTE_LINE_HEIGHT;
        }
        if has_session {
            above += m::CONTROL_HEIGHT + CHOICES_APART;
            column_height += m::SPACING + m::CONTROL_HEIGHT;
        }
        // The card grows down for a note of several rows and a question
        // under it, and what is under the card goes down as far; nothing
        // over the note's second row moves. Never nearer the power buttons
        // than ABOVE_POWER, with a keyboard's row that may not be there yet.
        let height = f32::from(cx.viewport_size().height);
        let lowest = (height - column_height) / 2.0 + BELOW_CENTRE + above + m::CONTROL_HEIGHT;
        let power = height - POWER_INSET - m::CONTROL_HEIGHT;
        let room = power - ABOVE_POWER - lowest;
        let p = theme::palette();
        // (A password entered during the check goes on being checked.)
        let checking = self.shown.asking && self.sent() || self.shown.again == Again::Wait && self.kept(field, cx);
        let (note, question, error) = if checking { (olo_kit::tr!("Checking…").to_owned(), String::new(), false) } else { (self.shown.note.clone(), self.shown.question.clone(), self.shown.error) };
        let color = if error { style::c(olo_theme::readable(p.failure, p.panel_background, 4.5)) } else { style::secondary_text(&p) };
        let first = inset + PICTURE + inset + m::CONTROL_HEIGHT + inset + 4.0;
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
        above += more;
        let under = note.as_ref().map_or(0.0, |note| note.growth() + olo_kit::NOTE_ROW + m::TIGHT);
        let note = note.map(|note| note.draw(first, color));
        let question = question.map(|question| question.draw(first + under, style::c(p.panel_text)));
        // (The column is centred, so when it grows its top rises by half of
        // that.)
        let down = BELOW_CENTRE + more / 2.0;
        let mut card = div().relative().left(px(dx)).top(px(down)).w(px(PANEL.0)).h(px(PANEL.1 + more)).child(face).child(portrait).children(note).children(question);
        // Several people: who, chosen from a menu beside the picture.
        if several {
            let names: Vec<SharedString> = self.shown.users.iter().map(|u| u.full_name.clone().into()).collect();
            let chooser = MenuField::new("who", names, self.shown.chosen.unwrap_or(0)).on_change(|i, _| olo_kit::proxy().send(Msg::Choose(*i)));
            card = card.child(div().absolute().left(px(inset + PICTURE + inset)).right(px(inset)).top(px(inset + (PICTURE - m::CONTROL_HEIGHT) / 2.0)).child(chooser));
        }
        let control = div().absolute().left(px(inset)).right(px(inset)).top(px(inset + PICTURE + inset)).h(px(m::CONTROL_HEIGHT)).child(TextControl::new(cx, field));
        card = card.child(control);
        let mut column = div().relative().flex().flex_col().items_center().gap(px(m::SPACING)).child(card);
        // (What follows the card is moved down with it.)
        let mut below = down;
        // A device at the login screen: where from, REMOTE_LINE_GAP under
        // the card (the column's own gap taken back), the session after it.
        if let Some(text) = remote {
            below += olo_kit::REMOTE_LINE_GAP - m::SPACING;
            column = column.child(div().relative().top(px(below)).w(px(PANEL.0 * 2.0)).h(px(olo_kit::REMOTE_LINE_HEIGHT)).child(olo_kit::remote_line(text)));
        }
        // The session and the keyboard's layout, each where there's a
        // choice, one under the other and as wide.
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
        let mut choosers: Vec<Element> = choosers.into_iter().map(|c| c.on_desktop_color(self.desktop).width(width).into_element()).collect();
        if let [only] = layouts.as_slice() {
            choosers.push(keyboard_name(only.clone(), self.desktop));
        }
        // (The panel stands where it did with the session alone under it: a
        // keyboard's row comes after a refused password, and nothing over
        // it may move.)
        let under = |row: Element| div().w(px(PANEL.0)).h(px(m::CONTROL_HEIGHT)).flex().justify_center().child(row);
        let mut choosers = choosers.into_iter();
        if has_session {
            column = column.children(choosers.next().map(|session| under(session).relative().top(px(below))));
        }
        column = column.children(choosers.next().map(|keyboard| div().absolute().left_0().right_0().top(px(down + above)).flex().justify_center().child(under(keyboard))));
        div().absolute().inset_0().flex().items_center().justify_center().child(column)
    }
}

/// The one keyboard layout there is, said: there is nothing to choose.
fn keyboard_name(name: SharedString, [r, g, b]: [u8; 3]) -> Element {
    let said = olo_kit::tr!("Keyboard: {}", name);
    let ground = [r, g, b, 255];
    canvas(move |g, b| {
        let ink = style::c(olo_theme::readable(theme::palette().desktop_text, ground, 4.5));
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
        .bottom(px(POWER_INSET))
        .flex()
        .justify_center()
        .gap(px(m::SPACING))
        .child(button("Sleep", Power::Suspend))
        .child(button("Restart", Power::Restart))
        .child(button("Shut Down", Power::PowerOff))
        .into_element()
}

/// If the answer would be too long on the wire, the same login can
/// still answer. Keep the state before that answer, without its text.
struct Refused {
    login: u64,
    answer: Option<(bool, bool)>,
}

type Pending = (Request, Refused);

/// The panel never waits on the daemon's socket. One writer preserves
/// the order of login choices, answers and requests to start a session.
struct Writer {
    socket: Arc<UnixStream>,
    queue: mpsc::SyncSender<Pending>,
}

impl Writer {
    fn channel(socket: Arc<UnixStream>) -> (Self, mpsc::Receiver<Pending>) {
        // Normally only one answer can be pending. Leave room for user
        // and session changes while the daemon reads it.
        let (queue, requests) = mpsc::sync_channel(8);
        (Self { socket, queue }, requests)
    }

    fn start(socket: Arc<UnixStream>, send: impl Fn(Msg) + Send + 'static) -> io::Result<Self> {
        let (writer, requests) = Self::channel(Arc::clone(&socket));
        std::thread::Builder::new().name("login requests".into()).spawn(move || {
            let mut stream = socket.as_ref();
            for (request, refused) in requests {
                if let Err(e) = olo_greet::write_line(&mut stream, &request) {
                    if e.kind() == io::ErrorKind::FileTooLarge {
                        send(Msg::TooLong(refused));
                    } else {
                        // Wake the reader. It reports the lost connection once.
                        let _ = socket.shutdown(std::net::Shutdown::Both);
                        break;
                    }
                }
            }
        })?;
        Ok(writer)
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // Release an outstanding write as well as the reader.
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

/// A replacement greeter ends this reader's connection. The old greeter
/// must leave it that way.
fn listen(mut connect: impl FnMut() -> io::Result<UnixStream>, send: impl Fn(Msg) + Clone + Send + 'static) -> io::Result<()> {
    // The daemon may still be opening its socket. Allow a short startup
    // delay, before any request or answer can have crossed the connection.
    let mut waits = [10, 20, 40, 80, 160, 320, 640, 1000].into_iter();
    let mut socket = loop {
        match connect() {
            Ok(socket) => break socket,
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused | io::ErrorKind::Interrupted) => {
                let Some(ms) = waits.next() else { return Err(e) };
                std::thread::sleep(Duration::from_millis(ms));
            }
            Err(e) => return Err(e),
        }
    };
    socket.set_write_timeout(Some(unanswered::PATIENCE))?;
    olo_greet::write_line(&mut socket, &Request::Sessions)?;
    olo_greet::write_line(&mut socket, &Request::Users)?;
    let socket = Arc::new(socket);
    send(Msg::Connected(Writer::start(Arc::clone(&socket), send.clone())?));
    for line in BufReader::new(socket.as_ref()).lines() {
        match serde_json::from_str::<Event>(&line?) {
            Ok(event) => send(Msg::Heard(event)),
            Err(e) => tracing::warn!("from the login daemon: {e}"),
        }
    }
    Ok(())
}

fn main() {
    olo_crash::install();
    // SAFETY: no thread has been started yet.
    unsafe { auth::speak_the_computers_language() };
    olo_kit::run(APP_ID, |app| {
        // As a device connects over Remote Desktop, the computer's own
        // displays go, and every window with them, before there is one on
        // the device's: the login screen goes on through that moment.
        olo_kit::stay_resident();
        let desktop = olo_kit::settings::current().unwrap_or_default().workspace_color(0);
        let last: Last = std::fs::read_to_string(last_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let greeter = Rc::new(RefCell::new(Greeter::new(last, last_path(), desktop)));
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
        if let Err(e) = std::thread::Builder::new().name("login daemon".into()).spawn(move || {
            let socket = olo_greet::socket_path();
            let out = proxy.clone();
            let why = match listen(|| UnixStream::connect(&socket), move |msg| out.send(msg)) {
                Ok(()) => olo_kit::tr!("its connection ended").to_owned(),
                Err(e) => e.to_string(),
            };
            proxy.send(Msg::Gone(why));
        }) {
            greeter.borrow_mut().heard(Msg::Gone(e.to_string()));
        }
        olo_kit::message_handler(app, move |m, app| {
            if let Ok(m) = m.downcast::<Msg>() {
                let mut greeter = greeter.borrow_mut();
                greeter.heard(*m);
                if let Some(wait) = greeter.again.take() {
                    let login = greeter.begun;
                    app.looper().after(wait, move |_| olo_kit::proxy().send(Msg::Again(login)));
                }
                // (Only where the wait for an answer has no timer.)
                if let Some(left) = greeter.wait.as_ref().and_then(unanswered::Wait::wakes_in) {
                    app.looper().after(left, |_| olo_kit::proxy().send(Msg::Unanswered));
                }
            }
        });
    });
}

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

/// A greeter with Sam chosen and the requests awaiting the writer.
#[cfg(test)]
fn at_the_login_screen() -> (Greeter, mpsc::Receiver<Pending>) {
    let (writer, requests) = Writer::channel(Arc::new(UnixStream::pair().unwrap().0));
    let mut greeter = Greeter { to_daemon: Some(writer), ..Greeter::new(Last::default(), PathBuf::from("/nonexistent/greeter.json"), [0; 3]) };
    greeter.heard(Msg::Heard(Event::Users { users: vec![User { name: "sam".into(), full_name: "Sam".into(), picture: None }] }));
    assert_eq!(begun(&requests), 1);
    (greeter, requests)
}

#[cfg(test)]
fn asked_of(daemon: &mpsc::Receiver<Pending>) -> Vec<Request> {
    daemon.try_iter().map(|(request, _)| request).collect()
}

#[cfg(test)]
fn begun(daemon: &mpsc::Receiver<Pending>) -> usize {
    asked_of(daemon).iter().filter(|request| matches!(request, Request::Begin { .. })).count()
}

#[cfg(test)]
fn prompt(kind: PromptKind, text: &str) -> Msg {
    Msg::Heard(Event::Prompt { login: None, by: Way::Password, kind, text: text.into() })
}

/// The panel sends `text` for what the field is for.
#[cfg(test)]
fn answer(greeter: &mut Greeter, text: &str) {
    greeter.heard(Msg::Submit(greeter.turn, text.into()));
}

#[test]
fn a_late_daemon_is_contacted_again_only_until_the_first_connection() {
    use std::io::Write as _;

    let (stream, mut daemon) = UnixStream::pair().unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    daemon.set_nonblocking(true).unwrap();
    writeln!(daemon, r#"{{"type":"users","users":[]}}"#).unwrap();
    daemon.shutdown(std::net::Shutdown::Write).unwrap();
    let mut attempts = [Err(io::ErrorKind::NotFound.into()), Ok(stream)].into_iter();
    let (tx, rx) = mpsc::channel();
    listen(|| attempts.next().expect("the greeter must not reconnect after EOF"), move |reply| tx.send(reply).unwrap()).unwrap();
    let replies = rx.try_iter().collect::<Vec<_>>();
    assert!(matches!(replies.as_slice(), [Msg::Connected(_), Msg::Heard(Event::Users { .. })]));
    assert_eq!(olo_greet::messages::<Request>(&daemon).collect::<Vec<_>>(), [Request::Sessions, Request::Users]);

    let mut denied = Some(Err(io::ErrorKind::PermissionDenied.into()));
    let result = listen(|| denied.take().expect("permission errors are final"), |_| panic!("sent a message on a refused connection"));
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn a_stalled_login_daemon_leaves_the_panel_free_and_gets_answers_in_order() {
    use std::io::{Read as _, Write as _};

    let (mut socket, daemon) = UnixStream::pair().unwrap();
    let guard = Duration::from_secs(3);
    socket.set_nonblocking(true).unwrap();
    let mut queued = 0;
    loop {
        match socket.write(&[b' '; 4096]) {
            Ok(0) => panic!("the socket closed"),
            Ok(n) => queued += n as u64,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("{e}"),
        }
    }
    socket.set_nonblocking(false).unwrap();
    socket.set_write_timeout(Some(guard)).unwrap();
    daemon.set_read_timeout(Some(guard)).unwrap();
    let mut greeter = Greeter { to_daemon: Some(Writer::start(Arc::new(socket), |_| {}).unwrap()), asking: true, ..Greeter::new(Last::default(), PathBuf::from("/nonexistent/greeter.json"), [0; 3]) };

    // The reader can only resume after the panel handles both requests.
    answer(&mut greeter, "sample");
    assert!(greeter.checking, "the panel waited for the daemon to read");
    assert!(greeter.ask(Request::Sessions));
    assert_eq!(io::copy(&mut (&daemon).take(queued), &mut io::sink()).unwrap(), queued);
    let mut requests = olo_greet::messages(&daemon);
    assert_eq!(requests.next(), Some(Request::Answer { login: Some(0), text: Some("sample".into()) }));
    assert_eq!(requests.next(), Some(Request::Sessions));
}

#[test]
fn a_shorter_answer_can_be_sent_after_one_that_would_not_fit() {
    let (mut greeter, _requests) = at_the_login_screen();
    let (socket, daemon) = UnixStream::pair().unwrap();
    let guard = Duration::from_secs(3);
    daemon.set_read_timeout(Some(guard)).unwrap();
    let (tx, rx) = mpsc::channel();
    greeter.to_daemon = Some(Writer::start(Arc::new(socket), move |msg| tx.send(msg).unwrap()).unwrap());
    greeter.heard(prompt(PromptKind::Secret, "Password:"));
    let turn = greeter.turn;
    let large = "\n".repeat(512 * 1024);
    answer(&mut greeter, &large);
    greeter.heard(rx.recv_timeout(guard).unwrap());
    assert!(greeter.shown().asking && greeter.shown().error);
    assert_ne!(greeter.turn, turn, "the field must take another answer");
    answer(&mut greeter, "small");
    assert_eq!(olo_greet::messages(&daemon).next(), Some(Request::Answer { text: Some("small".into()), login: Some(greeter.begun) }));

    // An earlier login's refusal must not open the field on the new one.
    greeter.wait = Some(unanswered::Wait::without_timer(unanswered::PATIENCE));
    greeter.heard(prompt(PromptKind::Visible, "Which role?"));
    answer(&mut greeter, &large);
    greeter.heard(Msg::Choose(0));
    greeter.heard(rx.recv_timeout(guard).unwrap());
    assert!(!greeter.shown().asking && !greeter.shown().error);
}

#[test]
fn a_new_login_ignores_the_previous_logins_replies() {
    let (mut greeter, daemon) = at_the_login_screen();
    let first = greeter.begun;
    greeter.heard(Msg::Choose(0));
    let begin = serde_json::to_value(daemon.try_recv().unwrap().0).unwrap();
    let prompt = |login| serde_json::json!({"type":"prompt", "by":"password", "kind":"visible", "text":"Which role?", "login":login});
    let before = greeter.note();
    for event in [
        prompt(first),
        serde_json::json!({"type":"failed", "by":"password", "reason":"Denied", "wrong":true, "login":first}),
        serde_json::json!({"type":"authenticated", "by":"password", "login":first}),
        serde_json::json!({"type":"error", "reason":"No such session", "login":first}),
    ] {
        greeter.heard(Msg::Heard(serde_json::from_value(event).unwrap()));
        assert!(!greeter.shown().asking);
        assert_eq!(greeter.note(), before);
        assert!(asked_of(&daemon).is_empty());
    }
    let current = begin["login"].as_u64().unwrap();
    assert_ne!(current, first);
    greeter.heard(Msg::Heard(serde_json::from_value(prompt(current)).unwrap()));
    assert!(greeter.shown().asking);
}

/// Presses `key` in `window`: what is in the field after it, and the layout
/// the row shows.
#[cfg(test)]
fn press(window: &WindowHandle<Screen>, key: &str, types: Option<&str>) -> (String, usize) {
    let keystroke = olo_kit::Keystroke { key: key.into(), key_char: types.map(str::to_owned), ..Default::default() };
    key_down(window, KeyDownEvent { keystroke, is_held: false })
}

#[cfg(test)]
fn key_down(window: &WindowHandle<Screen>, key: KeyDownEvent) -> (String, usize) {
    use olo_kit::lint::HANG_GUARD;
    let (tx, rx) = mpsc::channel();
    window.update(move |_, cx| tx.send(cx.headless_key_event(key)).unwrap());
    rx.recv_timeout(HANG_GUARD).unwrap().recv_timeout(HANG_GUARD).expect("the window takes the key");
    let (tx, rx) = mpsc::channel();
    window.update(move |screen, cx| {
        let text = screen.field.as_ref().unwrap().read(cx).text().to_owned();
        tx.send((text, screen.shown.keyboard.1)).unwrap();
    });
    rx.recv_timeout(HANG_GUARD).unwrap()
}

/// Once the field in `window` takes what is typed.
#[cfg(test)]
fn takes(window: &WindowHandle<Screen>, what: &str) {
    olo_kit::lint::until_drawn(window, what, |screen, cx| screen.field.as_ref().is_some_and(|f| f.read(cx).enabled() && f.is_focused(cx)));
    olo_kit::lint::drawn(window, |_| ());
}

/// People type the password again during "Checking…", and what they typed was
/// lost. It stays, and Return is kept, for the next login after a wrong
/// password. That login may say first that the account is locked, or ask for
/// a code: then nothing is sent, and a code's field is empty. Nor is anything
/// where PAM said something with the refusal, the daemon doesn't say what was
/// wrong, or an input method changed the text since Return. Escape goes back
/// from a question to the password, and a Return held down answers none.
#[test]
fn a_password_typed_during_the_check_is_for_the_next_login_alone() {
    use olo_kit::lint;

    let home = test_dir::new("greeter-password-");
    let ran = lint::own_program_with("a_password_typed_during_the_check_is_for_the_next_login_alone", |command| {
        command.env("HOME", home.path()).env("XDG_STATE_HOME", home.path().join("state")).env("OLO_LANGUAGE", "en").env_remove(olo_protocol::SOCKET_ENV);
    });
    if ran.is_some() {
        return;
    }
    let (opened, opens) = mpsc::channel();
    let _ended = lint::program_that_ends(move |app| {
        let window = open_screen([0; 3], Some("DP-1".into()), true);
        let (mut greeter, daemon) = at_the_login_screen();
        greeter.screens = vec![(Some("DP-1".into()), 0, window.clone())];
        opened.send((window, daemon)).unwrap();
        olo_kit::message_handler(app, move |m, _| greeter.heard(*m.downcast::<Msg>().unwrap()));
    });
    let (window, daemon) = opens.recv_timeout(lint::HANG_GUARD).unwrap();
    let mut asked = std::iter::from_fn(|| Some(daemon.recv_timeout(lint::HANG_GUARD).expect("the daemon is asked").0));
    let login = std::cell::Cell::new(1);
    let sent = |text: &str| Some(Request::Answer { text: Some(text.into()), login: Some(login.get()) });
    let begins = || {
        login.set(login.get() + 1);
        Some(Request::Begin { user: "sam".into(), login: Some(login.get()) })
    };
    let proxy = olo_kit::proxy();
    let types = |text: &str| {
        takes(&window, "a field that takes text");
        for key in text.chars().map(String::from) {
            press(&window, &key, Some(&key));
        }
        press(&window, "enter", None).0
    };
    let shows = |note: &str, question: &str| {
        let shown = (note.to_owned(), question.to_owned());
        lint::until_drawn(&window, &format!("{shown:?}"), move |screen, _| screen.shown.asking && (&screen.shown.note, &screen.shown.question) == (&shown.0, &shown.1));
        press(&window, "shift", None).0
    };
    let refused = |wrong| proxy.send(Msg::Heard(Event::Failed { login: Some(login.get()), by: Way::Password, reason: "Authentication failure".into(), wrong }));
    let wrong = || refused(Some(true));
    let password = || proxy.send(prompt(PromptKind::Secret, "Password: "));

    password();
    assert_eq!(types("wrong"), "");
    assert_eq!(asked.next(), sent("wrong"));
    assert_eq!(types("right"), "right", "sent during the check");
    wrong();
    assert_eq!(asked.next(), begins());
    // (It is still being checked, as far as the person knows.)
    lint::until_drawn(&window, "the next login awaited", |screen, _| screen.shown.again == Again::Wait);
    let says = |words: &'static str| lint::drawn(&window, move |cx| cx.agent_nodes().iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|name| name.as_ref() == words)));
    assert_eq!((says("Checking…"), says("Incorrect password")), (true, false));
    password();
    assert_eq!(asked.next(), sent("right"));

    types("again");
    wrong();
    assert_eq!(asked.next(), begins());
    let locked = "The account is locked due to 3 failed logins.";
    proxy.send(prompt(PromptKind::Info, locked));
    password();
    assert_eq!(shows(&format!("Incorrect password\n{locked}"), ""), "again");
    // (With what it adds, so that one sent before isn't taken for it.)
    assert_eq!(types("st"), "");
    assert_eq!(asked.next(), sent("against"));
    for (says, whether_wrong) in [(Some("One try is left."), Some(true)), (None, None)] {
        types("again");
        says.into_iter().for_each(|says| proxy.send(prompt(PromptKind::Info, says)));
        refused(whether_wrong);
        assert_eq!(asked.next(), begins());
        password();
        assert_eq!(shows("Incorrect password", ""), "again", "sent after {says:?} and {whether_wrong:?}");
        assert_eq!(types("st"), "");
        assert_eq!(asked.next(), sent("against"));
    }
    // Cancelling the accent restores the selection. The earlier Return
    // must not send it. Typing replaces it before the next Return.
    types("again");
    let (tx, rx) = mpsc::channel();
    window.update(move |_, cx| tx.send(cx.headless_key("ctrl-a")).unwrap());
    rx.recv_timeout(lint::HANG_GUARD).unwrap().recv_timeout(lint::HANG_GUARD).expect("the window takes the key");
    window.update(|_, cx| ["´", ""].into_iter().for_each(|text| cx.headless_text_input(olo_kit::TextInputEvent::Mark(text.into()))));
    wrong();
    assert_eq!(asked.next(), begins());
    password();
    assert_eq!(shows("Incorrect password", ""), "again");
    types("against");
    assert_eq!(asked.next(), sent("against"), "the cancelled composition sent the earlier text");

    types("hunter2");
    proxy.send(prompt(PromptKind::Visible, "Which role? "));
    assert_eq!(shows("", "Which role?"), "", "a password in a field that shows its text");
    types("staff");
    assert_eq!(asked.next(), sent("staff"));
    assert_eq!(press(&window, "x", Some("x")).0, "", "typed while the answer to a question is checked");
    let code = || proxy.send(prompt(PromptKind::Secret, "Verification code: "));
    code();
    assert_eq!(shows("", "Verification code:"), "");
    key_down(&window, KeyDownEvent { keystroke: olo_kit::Keystroke { key: "enter".into(), ..Default::default() }, is_held: true });
    press(&window, "escape", None);
    assert_eq!(asked.next(), begins(), "a Return held down answered the question");
    // (A fresh one does, for a second factor that is optional.)
    password();
    takes(&window, "the password's field");
    types("right");
    assert_eq!(asked.next(), sent("right"));
    code();
    shows("", "Verification code:");
    press(&window, "enter", None);
    assert_eq!(asked.next(), sent(""));
}

/// A computer left at PAM's question is one the password was typed on, so the
/// login begins again two minutes after the last key. A key or an answer that
/// is there before the greeter hears that they are over (the computer slept)
/// comes too late. The first question waits for as long as it takes: where
/// that is a code's, each login begun sends one.
#[test]
fn only_a_question_after_an_answer_goes_back() {
    let (mut greeter, daemon) = at_the_login_screen();
    let (over, is_over) = mpsc::channel();
    // (A wait of no time at all.)
    greeter.wait = Some(unanswered::Wait::new(Duration::from_nanos(1), move || _ = over.send(())).unwrap());
    let code = || prompt(PromptKind::Secret, "Verification code: ");
    greeter.heard(code());
    greeter.heard(Msg::Key);
    for goes_back in [Msg::Unanswered, Msg::Back] {
        greeter.heard(goes_back);
        assert_eq!((greeter.asking, begun(&daemon)), (true, 0));
    }
    assert!(is_over.try_recv().is_err(), "a first question waits by the clock");
    answer(&mut greeter, "1234");
    greeter.heard(prompt(PromptKind::Secret, "Password: "));
    is_over.recv_timeout(olo_kit::lint::HANG_GUARD).expect("the wait never ended");
    greeter.heard(Msg::Unanswered);
    assert_eq!((greeter.asking, greeter.failure.is_none(), begun(&daemon)), (false, true, 1));
    for late in [|_: u64| Msg::Key, |turn: u64| Msg::Submit(turn, "open sesame".into())] {
        greeter.heard(code());
        answer(&mut greeter, "1234");
        greeter.heard(prompt(PromptKind::Secret, "Password: "));
        is_over.recv_timeout(olo_kit::lint::HANG_GUARD).expect("the wait never ended");
        asked_of(&daemon);
        greeter.heard(late(greeter.turn));
        assert_eq!((greeter.asking, asked_of(&daemon)), (false, vec![Request::Begin { user: "sam".into(), login: Some(greeter.begun) }]));
    }
    // A key pressed as the wait ended begins it again.
    greeter.wait = Some(unanswered::Wait::new(unanswered::PATIENCE, || {}).unwrap());
    greeter.heard(code());
    answer(&mut greeter, "1234");
    greeter.heard(prompt(PromptKind::Secret, "Password: "));
    greeter.heard(Msg::Key);
    greeter.heard(Msg::Unanswered);
    assert_eq!((greeter.asking, begun(&daemon)), (true, 0));
}

/// What was entered at the login screen and is on its way as a device
/// connects or leaves is no answer of whoever is there now. Nor is the
/// question theirs: the field takes nothing until their own login asks, and
/// there is none where nobody can sign in.
#[test]
fn an_answer_goes_with_the_device_it_was_entered_on() {
    let (mut greeter, daemon) = at_the_login_screen();
    let everyone = greeter.users.clone();
    for (device, users) in [(Some(RemoteDevice { name: "laptop".into(), network: "Tailscale".into() }), everyone), (None, Vec::new())] {
        greeter.heard(prompt(PromptKind::Visible, "Which role? "));
        let turn = greeter.turn;
        let login = Some(greeter.begun);
        greeter.heard(Msg::Heard(Event::Remote { device }));
        greeter.heard(Msg::Heard(Event::Prompt { login, by: Way::Password, kind: PromptKind::Visible, text: "Which role? ".into() }));
        greeter.heard(Msg::Submit(turn, "staff".into()));
        let nobody = users.is_empty();
        if nobody {
            greeter.heard(Msg::Heard(Event::Users { users: users.clone() }));
        }
        greeter.heard(Msg::Submit(greeter.turn, "staff".into()));
        assert_eq!((greeter.shown().asking, greeter.shown().question, asked_of(&daemon)), (false, String::new(), vec![]));
        if !nobody {
            greeter.heard(Msg::Heard(Event::Users { users }));
            greeter.heard(prompt(PromptKind::Secret, "Password: "));
            answer(&mut greeter, "open sesame");
            assert_eq!(
                asked_of(&daemon),
                [Request::Begin { user: "sam".into(), login: Some(greeter.begun) }, Request::Answer { text: Some("open sesame".into()), login: Some(greeter.begun) }],
                "they can't sign in"
            );
        }
    }
}

/// Someone with an expired or locked account who typed the right password
/// was told "Incorrect password". The daemon now says which it was, and the
/// greeter shows PAM's reason (its module's own error, if one gave it). An
/// earlier build's daemon, which runs till the computer restarts, doesn't
/// say. After each refusal the field takes a password again, and the refusal
/// stays till the person types: what the next login says goes under a wrong
/// password (that may have locked the account, and then without the banners
/// round the lockout), and shows nowhere else.
#[test]
fn only_a_wrong_password_is_called_one() {
    test_language::in_language("en", || {
        let expired = "User account has expired";
        let told = "Your account has expired; please contact your system administrator";
        let locked = ["The account is locked due to 3 failed logins.", "(10 minutes left to unlock)"];
        let lockout = locked.join(" ");
        for (wrong, module, reason, says) in [
            (Some(true), None, "Authentication failure", "Incorrect password".to_owned()),
            (Some(false), None, expired, format!("Can’t sign in\n{expired}")),
            (Some(false), Some(told), expired, format!("Can’t sign in\n{told}")),
            (Some(false), Some(" "), expired, format!("Can’t sign in\n{expired}")),
            (Some(false), None, &lockout, format!("Can’t sign in\n{lockout}")),
            // (An account PAM denies, in the words of a wrong password.)
            (Some(false), None, "Authentication failure", "Can’t sign in\nAuthentication failure".to_owned()),
            (None, None, "Authentication failure", "Incorrect password".to_owned()),
        ] {
            let (mut greeter, daemon) = at_the_login_screen();
            greeter.heard(prompt(PromptKind::Secret, "Password: "));
            answer(&mut greeter, "open sesame");
            if let Some(module) = module {
                greeter.heard(prompt(PromptKind::Error, module));
            }
            greeter.heard(Msg::Heard(Event::Failed { login: None, by: Way::Password, reason: reason.into(), wrong }));
            assert_eq!(greeter.note(), (says.clone(), true));
            assert_eq!(begun(&daemon), 1, "{says}");
            let wrong = says == "Incorrect password";
            assert_eq!(greeter.refused, wrong, "{says}");
            for notice in ["Welcome to Example Corp.", locked[0], locked[1], "Call 555 0100 for help.", ""] {
                greeter.heard(prompt(PromptKind::Info, notice));
            }
            greeter.heard(prompt(PromptKind::Secret, "Password: "));
            let says = if wrong { format!("{says}\n{lockout}") } else { says };
            assert_eq!(greeter.note(), (says, true), "gone before the person typed");
            assert!(greeter.asking);
        }
        // In, and then the session refused.
        let (mut greeter, daemon) = at_the_login_screen();
        greeter.sessions = vec![Session { id: "olo".into(), name: "Olo".into(), command: vec!["olo".into()], desktop_names: vec![] }];
        greeter.heard(prompt(PromptKind::Secret, "Password: "));
        answer(&mut greeter, "open sesame");
        greeter.heard(Msg::Heard(Event::Authenticated { login: None, by: Way::Password }));
        greeter.heard(Msg::Heard(Event::Error { login: None, reason: "no session “olo”".into(), cause: None }));
        assert_eq!((greeter.note(), begun(&daemon)), (("no session “olo”".into(), true), 1));
    });
}

/// The daemon tells a new greeter that the last session didn't start. The
/// greeter says so in the person's language, with the cause under it. An
/// earlier build's daemon sends one sentence of its own, shown as it is.
#[test]
fn a_session_that_didnt_start_is_said_till_the_person_types() {
    test_language::in_language("de", || {
        let (reason, cause) = ("the session couldn't start: olo-session: not there", "olo-session: not there");
        for (reason, cause, says) in [
            (reason, Some(cause.to_owned()), format!("Sitzung konnte nicht gestartet werden\n{cause}")),
            (reason, None, reason.to_owned()),
            ("Save has no account", Some("Save has no account".into()), "Sitzung konnte nicht gestartet werden\nFür „Save“ gibt es kein Konto.".into()),
            ("Only Save can sign in while a device is connected.", None, "Solange ein Gerät verbunden ist, kann sich nur Save anmelden.".into()),
            ("there's no session called Save", None, "Es gibt keine Sitzung mit dem Namen „Save“.".into()),
        ] {
            let (mut greeter, daemon) = at_the_login_screen();
            greeter.heard(Msg::Heard(Event::Error { login: None, reason: reason.into(), cause }));
            greeter.heard(prompt(PromptKind::Info, "Willkommen bei Olo"));
            greeter.heard(prompt(PromptKind::Secret, "Password: "));
            assert_eq!((greeter.note(), greeter.asking, begun(&daemon)), ((says, true), true, 0));
        }
    });
}

/// A reason of several rows makes the card taller: what is over it stays
/// where it was, what is under it goes down as far as the card grew, and
/// never onto the power buttons. The keyboard's row, which comes after a
/// wrong password, has its room kept, so nothing is cut again for it. A
/// question under a reason that leaves no room is there whole.
#[test]
fn a_long_reason_moves_only_what_is_under_it() {
    test_language::in_language("en", || {
        let mut lint = olo_kit::lint::Lint::new();
        let options = WindowOptions::new("Login", 1280.0, 800.0);
        let mut tree = |note: &str, question: &str, keyboards: usize, remote: bool| {
            let shown = Shown {
                panel: true,
                users: vec![User { name: "sam".into(), full_name: "Sam Example".into(), picture: None }],
                chosen: Some(0),
                sessions: vec!["Olo".into(), "GNOME".into()],
                keyboard: (["German", "French"].map(SharedString::from)[..keyboards].to_vec(), 0),
                note: note.into(),
                question: question.into(),
                error: true,
                remote: remote.then(|| "Connected from laptop over Tailscale".into()),
                ..Shown::default()
            };
            let nodes = lint.tree_after(&options, |cx| Screen::new([0; 3], true, cx), move |screen, cx| screen.message(ScreenMsg::Shown(Box::new(shown)), cx));
            // Where each is: its top, and its bottom.
            move |name: &str| {
                let node = nodes.iter().find(|n| n.name.as_deref().is_some_and(|s| s.trim_end_matches(':') == name));
                node.map(|n| (n.y, n.y + n.height)).unwrap_or_else(|| panic!("no {name}"))
            }
        };
        let short = "Can’t sign in";
        let long = format!("{short}\n{} Retry in 8 minutes.", "/nonexistent/olo-session".repeat(60));
        for (remote, under) in [(false, "Session"), (true, "Connected from laptop over Tailscale")] {
            let (one, many) = (tree(short, "", 2, remote), tree(&long, "", 2, remote));
            let grew = many(&long).1 - one(short).1;
            assert!(grew > 100.0, "{grew}");
            for still in ["Password", "Sleep"] {
                assert_eq!(one(still), many(still), "{still} moved");
            }
            assert!((one(short).0 - many(&long).0).abs() < 0.01, "its first row moved");
            // (Its rows' ends are on whole pixels, as the text is drawn.)
            let down = [under, "Keyboard"].map(|lower| many(lower).0 - one(lower).0);
            assert!(down[0] == down[1] && (down[0] - grew).abs() <= 1.0, "{down:?}, the card {grew}");
            assert!(many("Keyboard").1 + ABOVE_POWER <= many("Sleep").0 + 0.01);
            assert_eq!(tree(&long, "", 0, remote)(&long), many(&long), "cut again for the keyboard's row");
        }
        let question = "Which role?\nstaff\noperator\nadministrator";
        let (one, alone, both) = (tree(short, "", 2, false), tree("", question, 2, false), tree(&long, question, 2, false));
        assert_eq!(alone(question).0, one(short).0, "not in the first row's place");
        assert_eq!(both(question).1 - both(question).0, alone(question).1 - alone(question).0, "the question is cut");
        let apart = both(question).0 - both(&long).1;
        assert!((apart - m::TIGHT).abs() <= 1.0, "{apart} between them");
        assert!(both(question).1 < both("Session").0 && both("Keyboard").1 + ABOVE_POWER <= both("Sleep").0 + 0.01);
    });
}

/// The field said "Password" and hid what was typed whatever PAM asked for.
/// It is for the answer PAM waits for, under the name of the question, and
/// shows it where PAM would. A password typed before such a question came is
/// never there to read.
#[test]
fn the_field_is_for_what_is_asked() {
    test_language::in_language("en", || {
        let mut lint = olo_kit::lint::Lint::new();
        let options = WindowOptions::new("Login", 1280.0, 800.0);
        // The field's name and what is read of its text once `typed`, and
        // once `next` shows then; and whether `question` is said under it.
        let mut field = |now: Shown, typed: &'static str, next: Option<Shown>, question: &str| {
            let nodes = lint.tree_after(
                &options,
                |cx| Screen::new([0; 3], true, cx),
                move |screen, cx| {
                    screen.message(ScreenMsg::Shown(Box::new(now)), cx);
                    screen.field.as_ref().unwrap().update(cx, |f, cx| f.insert(typed, cx));
                    next.into_iter().for_each(|next| screen.message(ScreenMsg::Shown(Box::new(next)), cx));
                },
            );
            let field = nodes.iter().find(|n| matches!(n.role.as_str(), "TextInput" | "PasswordInput")).expect("the field");
            let said = nodes.iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(question));
            (field.role.clone(), field.name.clone().unwrap_or_default(), field.value.clone(), said)
        };
        let (mut greeter, _daemon) = at_the_login_screen();
        let field_for = |name: &str, value: &str, said: bool| ("TextInput".to_owned(), name.to_owned(), (!value.is_empty()).then(|| value.to_owned()), said);
        let secret = |name: &str, said: bool| ("PasswordInput".to_owned(), name.to_owned(), None, said);
        greeter.heard(prompt(PromptKind::Secret, "Password: "));
        let password = greeter.shown();
        assert_eq!(field(password.clone(), "open", None, "Enter your password"), secret("Password", true));
        // (A question without words is the password's.)
        greeter.heard(prompt(PromptKind::Visible, " "));
        assert_eq!(field(greeter.shown(), "open", None, "Enter your password"), secret("Password", true));
        greeter.heard(prompt(PromptKind::Secret, "Verification code: "));
        assert_eq!(field(greeter.shown(), "1234", None, "Verification code:"), secret("Verification code:", true));
        greeter.heard(prompt(PromptKind::Visible, "\nWhich role?\n\nstaff or operator \n"));
        let (role, asks) = (greeter.shown(), "Which role?\nstaff or operator");
        assert_eq!(field(role.clone(), "operator", None, asks), field_for(asks, "operator", true));
        assert_eq!(field(password, "open sesame", Some(role), asks), field_for(asks, "", true));
        // Answered, it isn't asked any more. The next login begins with the
        // password.
        answer(&mut greeter, "operator");
        assert_eq!(field(greeter.shown(), "", None, asks), field_for(asks, "", false));
        greeter.heard(Msg::Choose(0));
        assert_eq!(field(greeter.shown(), "", None, asks), secret("Password", false));
        // What the login says before its question stays over it.
        let sent = "A code was sent to your phone.";
        greeter.heard(prompt(PromptKind::Info, sent));
        greeter.heard(prompt(PromptKind::Secret, "Verification code: "));
        assert_eq!(field(greeter.shown(), "1234", None, sent), secret("Verification code:", true));
    });
}

/// Where PAM refuses a login before it asks for anything, the greeter began
/// the next at once, and the next: 135 a second, with a process each, while
/// nobody touched the computer. Each now waits longer than the last, with the
/// reason still there to read (a lockout's, or PAM's words, which a banner
/// each login shows first took the place of), till PAM asks for a password
/// or the person chooses who logs in.
#[test]
fn a_login_refused_before_it_asks_is_begun_again_ever_more_slowly() {
    test_language::in_language("en", || {
        let (mut greeter, daemon) = at_the_login_screen();
        let failed = |reason: &str| Msg::Heard(Event::Failed { login: None, by: Way::Password, reason: reason.into(), wrong: Some(false) });
        let refused = || failed("Permission denied");
        let locked = ["The account is locked due to 3 failed logins.", "(10 minutes left to unlock)"];
        let lockout = locked.join(" ");
        for (wait, notices, reason) in [
            (1, &locked[..], &*lockout),
            (2, &locked, &lockout),
            (4, &["Welcome to Olo"], "Permission denied"),
            (8, &["Welcome to Olo"], "Permission denied"),
            (16, &[], "Permission denied"),
            (30, &[], "Permission denied"),
            (30, &locked, &lockout),
        ] {
            let says = (format!("Can’t sign in\n{reason}"), true);
            let before = greeter.note();
            for notice in notices {
                greeter.heard(prompt(PromptKind::Info, notice));
                assert!(wait == 1 || greeter.note() == before, "{:?}", greeter.note());
            }
            greeter.heard(failed(reason));
            assert_eq!((greeter.again.take(), begun(&daemon)), (Some(Duration::from_secs(wait)), 0));
            greeter.heard(Msg::Again(greeter.begun));
            assert_eq!((greeter.note(), begun(&daemon)), (says.clone(), 1));
        }
        // The person chooses meanwhile: that login begins, and no other.
        greeter.heard(refused());
        let waited = greeter.begun;
        greeter.heard(Msg::Choose(0));
        assert_eq!((greeter.again, begun(&daemon)), (None, 1));
        greeter.heard(Msg::Again(waited));
        assert_eq!(begun(&daemon), 0, "a login under way was begun again");
        greeter.heard(refused());
        assert_eq!(greeter.again.take(), Some(Duration::from_secs(1)));
        // (That was the last login's refusal, on its way as the person chose.
        // Theirs asks for the password, which they are typing by the time
        // the greeter would have begun another.)
        greeter.heard(prompt(PromptKind::Secret, "Password: "));
        greeter.heard(Msg::Again(greeter.begun));
        assert_eq!((greeter.asking, begun(&daemon)), (true, 0), "what the person typed is gone");
    });
}

/// Someone let in without a question whose session can't start (there is
/// none to start, or the daemon has it no more) was let in again at once,
/// and again. Each login waits longer than the last, and the sessions are
/// asked for again meanwhile.
#[test]
fn someone_let_in_with_no_session_to_start_is_let_in_ever_more_slowly() {
    test_language::in_language("en", || {
        let olo = Session { id: "olo".into(), name: "Olo".into(), command: vec!["olo".into()], desktop_names: vec![] };
        for (sessions, says) in [(vec![], "There’s no session to start"), (vec![olo], "no session “olo”")] {
            let (mut greeter, daemon) = at_the_login_screen();
            for wait in [1, 2, 4] {
                greeter.heard(Msg::Heard(Event::Sessions { sessions: sessions.clone() }));
                greeter.heard(Msg::Heard(Event::Authenticated { login: None, by: Way::Password }));
                if !sessions.is_empty() {
                    greeter.heard(Msg::Heard(Event::Error { login: None, reason: says.into(), cause: None }));
                }
                assert_eq!(greeter.note(), (says.into(), true));
                assert_eq!(greeter.again.take(), Some(Duration::from_secs(wait)));
                let asked = asked_of(&daemon);
                assert_eq!(asked.last(), Some(&Request::Sessions), "{asked:?}");
                greeter.heard(Msg::Again(greeter.begun));
                assert_eq!((greeter.note(), begun(&daemon)), ((says.into(), true), 1));
            }
        }
    });
}

/// (`a_password_is_typed_on_one_layout` types in the panel, which clears it.)
#[test]
fn a_refusal_and_a_disconnect_say_why_until_the_panel_is_typed_in() {
    olo_kit::words::set("de");
    let (mut greeter, _requests) = at_the_login_screen();
    greeter.checking = true;
    greeter.heard(Msg::Heard(Event::Failed { login: None, by: Way::Password, reason: "Authentication failure".into(), wrong: Some(true) }));
    assert_eq!(greeter.note(), ("Falsches Passwort".into(), true));
    greeter.heard(Msg::Typed { from: 0, any: true, read: true });
    assert_eq!(greeter.note(), ("Falsches Passwort".into(), true), "typed in a window that hasn't the panel");
    greeter.heard(Msg::Gone("EIO".into()));
    assert_eq!(greeter.note(), ("Anmeldedienst antwortet nicht (EIO)".into(), true));
    olo_kit::words::set("en");
    greeter.heard(Msg::Gone("EIO".into()));
    assert_eq!(greeter.note(), ("The login service isn’t answering (EIO)".into(), true));
}

/// A sign-in over Remote Desktop goes to Olo's session, the only one
/// `olo-login` offers then. It keeps both the session and the keyboard
/// layout saved in `greeter.json` for the next login at the computer.
#[test]
fn a_remote_sign_in_keeps_the_remembered_session() {
    let dir = test_dir::new("greeter-choice-");
    let last_path = dir.path().join("greeter.json");
    let old = r#"{"user":"alex","session":"gnome","keyboard":{"layout":"fr","variant":"bepo"}}"#;
    std::fs::write(&last_path, old).unwrap();
    let reader = std::fs::File::open(&last_path).unwrap();
    let last: Last = serde_json::from_str(&std::fs::read_to_string(&last_path).unwrap()).unwrap();
    let (ours, daemon) = UnixStream::pair().unwrap();
    daemon.set_read_timeout(Some(std::time::Duration::from_secs(15))).unwrap();
    let session = |id: &str| Session { id: id.into(), name: id.into(), command: vec![id.into()], desktop_names: vec![] };
    let users = vec![User { name: "sam".into(), full_name: "Sam".into(), picture: None }];
    let mut greeter = Greeter { to_daemon: Some(Writer::start(Arc::new(ours), |_| {}).unwrap()), users, chosen: Some(0), checking: true, ..Greeter::new(last, last_path.clone(), [0; 3]) };
    greeter.heard(Msg::Heard(Event::Remote { device: Some(RemoteDevice { name: "laptop".into(), network: "Tailscale".into() }) }));
    let layouts = olo_protocol::KeyboardLayouts {
        login: vec![olo_protocol::ComputerLayout { layout: "fr".into(), variant: "bepo".into(), loads: true, latin: true }],
        in_use: ("de".into(), String::new()),
        ..Default::default()
    };
    greeter.keyboard = Keyboard::of(&layouts, Box::new(|l| format!("{l:?}")));
    greeter.heard(Msg::Heard(Event::Sessions { sessions: vec![session("olo")] }));
    greeter.heard(Msg::Heard(Event::Authenticated { login: None, by: Way::Password }));
    let mut line = String::new();
    BufReader::new(&daemon).read_line(&mut line).unwrap();
    assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), Request::Start { session: "olo".into(), login: Some(greeter.begun) });
    olo_kit::store::flush();
    assert_eq!(std::io::read_to_string(reader).unwrap(), old, "saving the new choice changed the file a reader already had open");
    let kept: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&last_path).unwrap()).unwrap();
    assert_eq!(kept["user"], "sam");
    assert_eq!(kept["session"], "gnome", "the remote sign-in replaced the session remembered");
    assert_eq!(kept["keyboard"], serde_json::json!({"layout": "fr", "variant": "bepo"}));
    // The device gone, the whole list again: the remembered one chosen.
    greeter.heard(Msg::Heard(Event::Remote { device: None }));
    greeter.heard(Msg::Heard(Event::Sessions { sessions: vec![session("olo"), session("gnome")] }));
    assert_eq!(greeter.session, 1);
    greeter.heard(Msg::Heard(Event::Authenticated { login: None, by: Way::Password }));
    olo_kit::store::flush();
    let local: Last = serde_json::from_slice(&std::fs::read(&last_path).unwrap()).unwrap();
    assert_eq!(local.keyboard, Some(("de".to_owned(), String::new()).into()));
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
    use olo_kit::{MouseButton, lint, menu::choose_shown};
    use olo_protocol::{KeyboardLayouts, Reply, Request, SOCKET_ENV};
    use std::io::Write as _;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let home = test_dir::with_limit("greeter-layout-", 107 - "/app_server.sock".len());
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
    let (login, daemon) = UnixStream::pair().unwrap();
    daemon.set_read_timeout(Some(lint::HANG_GUARD)).unwrap();
    let _ended = lint::program_that_ends(move |app| {
        let screens = ["DP-1", "DP-2"].map(|name| (Some(name.to_owned()), 0, open_screen([0; 3], Some(name.into()), name == "DP-1")));
        for (.., window) in &screens {
            opened.send(window.clone()).unwrap();
        }
        let last = Last { keyboard: Some(("fr".to_owned(), String::new()).into()), ..Last::default() };
        let users = vec![User { name: "sam".into(), full_name: "Sam Example".into(), picture: None }];
        let mut greeter = Greeter {
            to_daemon: Some(Writer::start(Arc::new(login), |_| {}).unwrap()),
            users,
            chosen: Some(0),
            asking: true,
            screens: screens.into(),
            ..Greeter::new(last, home.path().join("greeter.json"), [0; 3])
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
    let proxy = olo_kit::proxy();
    let asks = || Msg::Heard(Event::Prompt { login: None, by: Way::Password, kind: PromptKind::Secret, text: "Verification code: ".into() });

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
    assert!(matches!(olo_greet::messages(&daemon).next(), Some(olo_greet::Request::Answer { text: Some(_), .. })));
    answer.send(Reply::Settings { settings: Default::default() }).unwrap();
    assert!(asked().is_none(), "French under a password that is being checked");
    // The panel goes back, and that field is empty too.
    panel_to("DP-1");
    left(&other);
    quiet(&window);

    // It is refused, and nothing is typed any more.
    proxy.send(Msg::Heard(Event::Failed { login: None, by: Way::Password, reason: "Authentication failure".into(), wrong: Some(true) }));
    settings("us");
    let answer = changes("fr");
    proxy.send(asks());
    lint::until_drawn(&window, "the question", |screen, _| screen.shown.asking);
    assert_eq!(press(&window, "b", Some("b")), ("".into(), 0), "typed on German still");
    // The panel goes to the other display and back before this one has emptied
    // its field, and there again. It says why all the while.
    let label = |window: &WindowHandle<Screen>, says: &'static str| {
        lint::drawn(window, move |cx| cx.agent_nodes().iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|name| name.as_ref() == says)))
    };
    let refusal = |window: &WindowHandle<Screen>| label(window, "Incorrect password");
    let question = |window: &WindowHandle<Screen>| label(window, "Verification code:");
    let has = |window: &WindowHandle<Screen>| lint::until_drawn(window, "the display with the panel", |screen, _| screen.shown.panel);
    let hangs = hang(&window);
    panel_to("DP-2");
    has(&other);
    // (What was entered there as the panel left is no answer.)
    let turn = lint::drawn(&other, |cx| cx.update_main_view(|screen: &mut Screen, _| screen.shown.turn)).unwrap();
    panel_to("DP-1");
    proxy.send(Msg::Submit(turn, "1234".into()));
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
    assert!(question(&window), "what to type is said only once something is");
    assert_eq!(press(&window, "d", Some("d")), ("d".into(), NONE_CHOSEN));
    lint::until_drawn(&window, "the refusal gone once the person types", |screen, _| !screen.shown.error);
    assert!(!refusal(&window) && question(&window));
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
    proxy.send(Msg::Typed { from: went, any: true, read: true });
    read();
    french();
    proxy.send(Msg::Held(went, Hold { again: true, answer: mpsc::channel().0 }, false));
    read();
    french();
}
