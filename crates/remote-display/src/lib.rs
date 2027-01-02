//! A kit view for a remote desktop. The host can choose the display size
//! and listen for phase changes. Only the native form starts a connection.

mod composition;
mod controls;
mod login;
mod surface;
#[cfg(test)]
mod tests;
mod trust;

use composition::Layout;
pub use composition::valid_composition;
pub use controls::SignInLayout;
pub use olo_rdp_client::{Frame, Input};
pub use surface::RemoteSurface;

use std::sync::{Arc, Mutex};

use olo_kit::{
    Bounds, Child, Cx, Element, FocusHandle, InteractiveElement as _, KeyDownEvent, ParentElement as _, Pixels, Size, Styled as _, View, WindowCx,
    app_access::{InstalledApp, RememberedAccess},
    div,
    widgets::{TextField, TextFieldEvent},
};
use olo_rdp_client::{Client, Event, Options};
use serde_json::{Value, json};
use trust::{Challenge, Trust};

enum State {
    Form(Option<String>),
    Connecting,
    Certificate(Challenge),
    SigningIn,
    Desktop(Child<RemoteSurface>, u16, u16),
}

struct Destination {
    computer: String,
    username: String,
}

pub struct RemoteDisplay {
    destination: Option<Destination>,
    layout: Option<Layout>,
    view_only: bool,
    computer: Child<TextField>,
    username: Child<TextField>,
    password: Child<TextField>,
    focus: FocusHandle,
    available: Size<Pixels>,
    resolution: (u16, u16),
    fit: bool,
    state: State,
    client: Option<Client>,
    attempt: u64,
    trust: Trust,
    login: Option<InstalledApp>,
    using_login: bool,
}

impl RemoteDisplay {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        Self::with_access(cx, RememberedAccess::default(), String::new())
    }

    /// Supply the installed app's permission store and trusted display name.
    pub fn with_access(cx: &mut Cx<Self>, remembered: RememberedAccess, title: String) -> Self {
        Self::with_login(cx, remembered, title, None)
    }

    /// Only the native app host can supply an installed app identity.
    pub fn with_login(cx: &mut Cx<Self>, remembered: RememberedAccess, title: String, login: Option<InstalledApp>) -> Self {
        // The form prints the complete value under a shortened field
        // before it accepts a password.
        let computer = cx.new_view(|_| TextField::new().name("Computer").may_shorten().no_controls().hint(SignInLayout::HINT).max_len(320).keeps_enter());
        let username = cx.new_view(|_| TextField::new().name("Username").may_shorten().no_controls().max_len(512).keeps_enter());
        let password = cx.new_view(|_| TextField::new().name("Password").password(true).secret(true).max_len(4096).keeps_enter());
        for (i, field) in [&computer, &username, &password].into_iter().enumerate() {
            cx.subscribe(field, move |v: &mut Self, e: &TextFieldEvent, cx| {
                if !matches!(v.state, State::Form(_)) {
                    return;
                }
                // Even an empty field can have a paste on its way for
                // the previous computer or account.
                if i < 2 && matches!(e, TextFieldEvent::Changed) {
                    v.attempt += 1;
                    v.password.update(cx, TextField::clear_secret);
                }
                match e {
                    TextFieldEvent::Entered if i == 0 => v.username.focus(cx),
                    TextFieldEvent::Entered if i == 1 => {
                        if v.password.read(cx).enabled() {
                            v.password.focus(cx);
                        }
                    }
                    TextFieldEvent::Entered => v.connect(cx),
                    _ if matches!(v.state, State::Form(Some(_))) => v.show(State::Form(None), cx),
                    _ => cx.invalidate(),
                }
            });
        }
        computer.focus(cx);
        Self {
            destination: None,
            layout: Some(Layout::default()),
            view_only: false,
            computer,
            username,
            password,
            focus: FocusHandle::new(),
            available: Size::default(),
            resolution: (1280, 800),
            fit: true,
            state: State::Form(None),
            client: None,
            attempt: 0,
            trust: Trust::new(remembered, title),
            login,
            using_login: false,
        }
    }

    /// A new app or model permission cannot inherit a pending request.
    /// A login already used for a connected desktop has no further role.
    pub fn set_app_login(&mut self, value: Option<InstalledApp>, cx: &mut Cx<Self>) {
        self.login = value;
        if self.using_login {
            self.disconnect(None, cx);
        } else if matches!(self.state, State::Form(_)) {
            // Ignore a queued click drawn for the previous permission.
            self.attempt += 1;
            cx.invalidate();
        }
    }

    /// Fit changes the current view. Resolution takes effect at the next connection.
    pub fn configure(&mut self, resolution: &str, fit: bool, cx: &mut Cx<Self>) {
        self.resolution = match resolution {
            "1600x900" => (1600, 900),
            "1920x1080" => (1920, 1080),
            _ => (1280, 800),
        };
        if self.fit != fit {
            self.fit = fit;
            if let State::Desktop(surface, ..) = &self.state {
                surface.update(cx, |v, cx| v.set_fit(fit, cx));
            }
        }
    }

    fn identity<'a>(&'a self, cx: &'a WindowCx) -> (&'a str, &'a str) {
        if let Some(target) = &self.destination { (&target.computer, &target.username) } else { (self.computer.read(cx).text(), self.username.read(cx).text()) }
    }

    /// Only the native host receives these two fields on a window restart.
    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        let (computer, username) = self.identity(cx);
        json!({"computer":computer,"username":username})
    }

    pub fn restore(&mut self, saved: &Value, cx: &mut Cx<Self>) {
        if !matches!(self.state, State::Form(_)) {
            return;
        }
        self.attempt += 1;
        self.password.update(cx, TextField::clear_secret);
        for (key, field, limit) in [("computer", &self.computer, 320), ("username", &self.username, 512)] {
            if let Some(value) = saved[key].as_str().filter(|s| s.len() <= limit && !s.chars().any(char::is_control)) {
                field.update(cx, |field, cx| field.set_text(value, cx));
            }
        }
        if !self.computer.read(cx).text().is_empty() && !self.username.read(cx).text().is_empty() {
            self.password.focus(cx);
        }
        // set_text refreshes each field without emitting Changed. Redraw
        // the account details and buttons for the restored computer and account.
        cx.invalidate();
    }

    /// The only information in a change event sent to OTalk.
    pub fn phase(&self) -> &'static str {
        match self.state {
            State::Form(None) => "idle",
            State::Form(Some(_)) => "failed",
            State::Connecting => "connecting",
            State::Certificate(..) => "certificate",
            State::SigningIn => "authenticating",
            State::Desktop(..) => "connected",
        }
    }

    fn show(&mut self, state: State, cx: &mut Cx<Self>) {
        let previous = self.phase();
        // A field can still have a paste in flight. The review and
        // session bar must identify the same computer we connected to.
        if matches!(self.state, State::Form(_)) && !matches!(state, State::Form(_)) {
            self.destination = Some(Destination { computer: self.computer.read(cx).text().trim().to_owned(), username: self.username.read(cx).text().trim().to_owned() });
        }
        self.state = state;
        if self.phase() != previous {
            cx.emit(self.phase().to_owned());
        }
        cx.invalidate();
    }

    fn visible_account(&self, cx: &WindowCx) -> bool {
        self.layout.is_some() && self.password.read(cx).enabled() && !self.computer.read(cx).text().trim().is_empty() && !self.username.read(cx).text().trim().is_empty()
    }

    fn ready(&self, cx: &WindowCx) -> bool {
        self.visible_account(cx) && !self.password.read(cx).text().is_empty()
    }

    fn saved_ready(&self, cx: &WindowCx) -> bool {
        self.layout.as_ref().is_some_and(Layout::offers_login) && self.login.as_ref().is_some_and(InstalledApp::current) && self.visible_account(cx)
    }

    fn choose_login(&mut self, cx: &mut Cx<Self>) {
        if olo_kit::agent::invoking() || !cx.is_window_shown() || !cx.is_window_active() || !matches!(self.state, State::Form(_)) || !self.saved_ready(cx) {
            return;
        }
        let Some(app) = self.login.clone() else { return };
        let (width, height) = self.resolution;
        let (address, username) = self.identity(cx);
        let active = self.trust.check();
        let options = Options::with_saved_login(address, username, width, height, move |target| login::choose(app, target, active));
        self.start(options, true, cx);
    }

    fn connect(&mut self, cx: &mut Cx<Self>) {
        if olo_kit::agent::invoking() || !matches!(self.state, State::Form(_)) || !self.ready(cx) {
            return;
        }
        let (width, height) = self.resolution;
        let options = Options::new(self.computer.read(cx).text(), self.username.read(cx).text(), self.password.read(cx).text().to_owned(), width, height);
        self.start(options, false, cx);
    }

    fn start(&mut self, options: Result<Options, String>, saved: bool, cx: &mut Cx<Self>) {
        let options = match options {
            Ok(options) => options,
            Err(why) => return self.show(State::Form(Some(why)), cx),
        };
        self.using_login = saved;
        self.password.update(cx, |f, cx| f.clear_secret(cx));
        self.focus.focus(cx);
        self.show(State::Connecting, cx);
        self.attempt += 1;
        let attempt = self.attempt;
        let view = cx.doer();
        // Keep one pending picture per activation. A slow window must not
        // queue a desktop-sized allocation for each update on the wire.
        let mut pending = Arc::new(Mutex::new(None));
        let active = self.trust.check();
        let app = self.login.clone();
        let options = options.before_sign_in(move || active() && (!saved || app.as_ref().is_some_and(InstalledApp::current)));
        let result = Client::start(options, move |event| {
            if let Event::Frame(frame) = event {
                let pending = Arc::clone(&pending);
                if pending.lock().unwrap().replace(frame).is_none() {
                    view.run(move |v, cx| {
                        let frame = pending.lock().unwrap().take();
                        if attempt == v.attempt
                            && let (Some(frame), State::Desktop(surface, ..)) = (frame, &v.state)
                        {
                            surface.update(cx, |pane, cx| pane.set_frame(frame, cx));
                        }
                    });
                }
                return;
            }
            if matches!(event, Event::Connected { .. }) {
                pending = Arc::new(Mutex::new(None));
            }
            view.run(move |v, cx| {
                if attempt == v.attempt && v.client.is_some() {
                    v.receive(event, cx);
                }
            });
        });
        match result {
            Ok(client) => {
                client.set_shown(cx.is_window_shown());
                self.client = Some(client);
            }
            Err(why) => self.disconnect(Some(why), cx),
        }
    }

    fn receive(&mut self, event: Event, cx: &mut Cx<Self>) {
        match event {
            Event::Certificate { fingerprint, reply } => self.certificate(fingerprint, reply, cx),
            Event::Authenticating => self.show(State::SigningIn, cx),
            Event::Connected { width, height } => {
                self.using_login = false;
                if let State::Desktop(surface, w, h) = &mut self.state {
                    surface.update(cx, RemoteSurface::clear);
                    *w = width;
                    *h = height;
                    cx.invalidate();
                    return;
                }
                let surface = cx.new_view(RemoteSurface::new);
                let attempt = self.attempt;
                cx.subscribe(&surface, move |v, input: &Input, cx| {
                    if v.attempt == attempt {
                        v.send(*input, cx);
                    }
                });
                surface.update(cx, |v, cx| {
                    v.set_view_only(self.view_only, cx);
                    v.set_fit(self.fit, cx);
                    v.focus(cx);
                });
                self.show(State::Desktop(surface, width, height), cx);
            }
            Event::CursorHidden(hidden) => {
                if let State::Desktop(surface, ..) = &self.state {
                    surface.update(cx, |v, cx| v.set_cursor_hidden(hidden, cx));
                }
            }
            Event::Disconnected(result) => self.disconnect(result.err(), cx),
            Event::Frame(_) => unreachable!("pictures go directly to the surface"),
        }
    }

    fn send(&mut self, input: Input, cx: &mut Cx<Self>) {
        // Permit releases already queued when an interactive view
        // switched to watching. No new input can start after that.
        if self.view_only && !matches!(input, Input::Button { pressed: false, .. } | Input::Key { pressed: false, .. } | Input::Character { pressed: false, .. }) {
            return;
        }
        if let Some(client) = &self.client
            && let Err(why) = client.send(input)
        {
            self.disconnect(Some(why), cx);
        }
    }

    /// Forward window deactivation here when the display is embedded.
    pub fn release_input(&mut self, cx: &mut Cx<Self>) {
        if let State::Desktop(surface, ..) = &self.state {
            surface.update(cx, RemoteSurface::release_input);
        }
    }

    fn disconnect(&mut self, error: Option<String>, cx: &mut Cx<Self>) {
        self.release_input(cx);
        self.trust.reset();
        self.client = None;
        self.using_login = false;
        if let Some(destination) = self.destination.take() {
            self.computer.update(cx, |f, cx| f.set_text(destination.computer, cx));
            self.username.update(cx, |f, cx| f.set_text(destination.username, cx));
        }
        self.view_only = self.layout.as_ref().is_some_and(|l| l.view_only);
        self.attempt += 1;
        olo_kit::menu::chord_context(cx, Some(0), 0.);
        self.show(State::Form(error), cx);
        self.password.focus(cx);
    }
}

impl View for RemoteDisplay {
    type Message = ();

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let Some(field) = self.editing(cx) else { return false };
        field.update(cx, |f, cx| {
            if f.is_composing() {
                return false;
            }
            match command {
                "undo" => f.undo_step(cx),
                "redo" => f.redo_step(cx),
                "copy" | "cut" if !f.is_password() && !f.selection().is_empty() => {
                    f.copy_to_clipboard();
                    if command == "cut" {
                        f.insert("", cx);
                    }
                }
                "paste" => f.paste_from_clipboard(cx),
                "select-all" => f.select_all_text(cx),
                _ => return false,
            }
            true
        })
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if !active {
            self.release_input(cx);
        }
    }

    /// Forward this here when the display is embedded. The connection and
    /// the desktop then rest while their window is out of sight.
    fn window_shown(&mut self, shown: bool, cx: &mut Cx<Self>) {
        if let Some(client) = &self.client {
            client.set_shown(shown);
        }
        if let State::Desktop(surface, ..) = &self.state {
            surface.update(cx, |v, cx| v.window_shown(shown, cx));
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let mut root = div().size_full().min_h_0().min_w_0().flex().flex_col().items_center().justify_center().track_focus(&self.focus);
        if matches!(self.state, State::Connecting | State::Certificate(..) | State::SigningIn) {
            root = root.on_key_down(cx.listener(|v, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    cx.stop_propagation();
                    v.disconnect(None, cx);
                }
            }));
        }
        root.on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
            if v.available != b.size {
                v.available = b.size;
                cx.invalidate();
            }
        }))
        .child(self.controls(cx))
    }
}
