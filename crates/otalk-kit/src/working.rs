//! What a window shows while Claude Code has a request: what it did so far,
//! or its terminal, and the buttons that help where the request stands. Ask
//! for a Change and App Update share it. The [`Session`] knows how the
//! request stands. Nothing here starts, stops or answers Claude Code. Each
//! button names a command, and the window carries it out with the person's
//! press.

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use olo_kit::{
    Bounds, Cx, Element, InteractiveElement as _, IntoElement as _, ParentElement as _, Pixels, ScrollHandle, SharedString, Size, Styled as _, View, div, en, metrics as m, px, theme, tr,
    widgets::{Button, ScrollView, StatusHeader, StepState, StringView, open_alert, step_row},
    words::tr_keyed,
};

use crate::agent::{self, Doing, Job, Limit, Notice, Pressed, Progress, Reason, Request, Session, State, Step};

/// Between a heading and the text under it. The rows of a list bring some
/// room of their own, so they stand half as far from theirs.
const UNDER: f32 = 4.0;

/// What a button under the page does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    Ask,
    AskAgain,
    SignIn,
    Install,
    Edit,
    Cancel,
    Stop,
    ShowTerminal,
    HideTerminal,
}

impl Act {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Act::Ask => en!("Ask Claude Code"),
            // Auto Approve has an Ask Again too, which asks a person. This
            // one gives Claude Code the request again.
            Act::AskAgain => tr_keyed("Ask Claude Code Again", "Ask Again"),
            Act::SignIn => en!("Sign In…"),
            Act::Install => en!("Install Claude Code…"),
            Act::Edit => en!("Edit Request…"),
            Act::Cancel => en!("Cancel Request"),
            Act::Stop => en!("Stop…"),
            Act::ShowTerminal => en!("Show Terminal"),
            Act::HideTerminal => en!("Hide Terminal"),
        }
    }

    pub(crate) fn command(self) -> &'static str {
        match self {
            Act::Ask => "ask-claude",
            Act::AskAgain => "ask-again",
            Act::SignIn => "sign-in",
            Act::Install => "install-claude",
            Act::Edit => "edit-request",
            Act::Cancel => "cancel-request",
            Act::Stop => "stop-request",
            Act::ShowTerminal | Act::HideTerminal => "show-terminal",
        }
    }
}

/// The buttons for how a request stands: a change of mind at the left and
/// what helps at the right, with whether Return presses that one. Return
/// presses nothing while nothing needs doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Acts {
    pub(crate) left: Act,
    pub(crate) right: Option<(Act, bool)>,
}

fn acts(job: Job, state: &State, shown: bool) -> Acts {
    let terminal = if shown { Act::HideTerminal } else { Act::ShowTerminal };
    // Nobody works on it any more. OTalk wrote the request about an update,
    // so that one has no words to change.
    let back = if job == Job::Update { Act::Cancel } else { Act::Edit };
    let (left, right) = match state.progress {
        Progress::Saved => (back, Some((Act::Ask, true))),
        Progress::Starting | Progress::Working => (Act::Stop, Some((terminal, false))),
        Progress::Waiting => (Act::Stop, Some((Act::ShowTerminal, false))),
        // Another window has the question, so the way to answer is a button.
        Progress::Asking { .. } if state.elsewhere => (Act::Stop, Some((Act::ShowTerminal, true))),
        Progress::Asking { .. } | Progress::SigningIn | Progress::Drafted => (Act::Stop, None),
        Progress::Stopped(Reason::NotInstalled) => (back, Some((Act::Install, true))),
        Progress::Stopped(Reason::SignedOut) => (back, Some((Act::SignIn, true))),
        Progress::Stopped(Reason::Limit(Limit::Menu)) => (back, None),
        // It goes on by itself, and asking again would not help before that.
        Progress::Stopped(Reason::Limit(Limit::Continues)) => (Act::Stop, Some((terminal, false))),
        Progress::Stopped(Reason::Lost) => (Act::Stop, Some((Act::ShowTerminal, true))),
        Progress::Stopped(_) => (back, Some((Act::AskAgain, true))),
    };
    Acts { left, right }
}

/// How the step that Claude Code has stands.
pub(crate) fn mark(progress: Progress) -> StepState {
    match progress {
        Progress::Saved => StepState::Yours,
        Progress::Starting | Progress::Working | Progress::Waiting | Progress::Drafted => StepState::Working,
        Progress::Asking { .. } | Progress::SigningIn | Progress::Stopped(Reason::NotInstalled | Reason::SignedOut | Reason::Limit(Limit::Menu)) => StepState::Asking,
        Progress::Stopped(_) => StepState::Stopped,
    }
}

/// The one place that says how a job stands. A stop takes the place of the
/// usual icon, as an alert has its own.
pub(crate) fn header(stopped: bool, icon: &SharedString, title: impl Into<SharedString>, said: impl Into<SharedString>) -> Element {
    let icon = if stopped { SharedString::new_static("warning") } else { icon.clone() };
    StatusHeader::new(icon, title, said).into_element()
}

pub(crate) fn complain<V: View>(title: &str, reason: &str, cx: &mut Cx<V>) {
    open_alert(cx, title, "warning", reason, &["OK"], |_, _| {});
}

/// Claude Code's own page about installing it.
pub(crate) fn install() {
    olo_kit::links::open_with_policy("https://code.claude.com/docs/en/quickstart", olo_kit::links::Policy::WebOnly);
}

/// The person answers this in the terminal. At a usage limit Claude Code can
/// show a menu, which is a question too.
fn asks(progress: Progress) -> bool {
    matches!(progress, Progress::Asking { .. } | Progress::SigningIn | Progress::Stopped(Reason::Limit(Limit::Menu)))
}

/// The terminal comes up by itself where the person has something to read or
/// answer in it.
fn opens(state: &State) -> bool {
    state.tab && !state.elsewhere && (asks(state.progress) || matches!(state.progress, Progress::Stopped(Reason::NoDraft | Reason::Sandbox)))
}

fn plain(progress: Progress, reason: Option<String>) -> State {
    State { progress, steps: Vec::new(), resets: None, reason, tab: false, elsewhere: false }
}

fn clock(at: SystemTime) -> String {
    olo_kit::clock::local(at.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)).clock()
}

/// A well of titled sections that scrolls.
pub(crate) fn well(scroll: &ScrollHandle, sections: impl IntoIterator<Item = Element>) -> Element {
    let page = div().w_full().flex().flex_col().p(px(m::BOX_INSET)).gap(px(m::WINDOW_INSET)).children(sections);
    ScrollView::new(scroll).auto_hide(true).background(theme::palette().document_background).child(page).into_element()
}

/// A bold heading over the text that belongs to it.
pub(crate) fn titled(title: impl Into<SharedString>, text: StringView) -> Element {
    headed(title, UNDER, [text.into_element()])
}

/// A bold heading over a list of rows, each `metrics::LIST_ROW` tall.
pub(crate) fn listed(title: impl Into<SharedString>, rows: impl IntoIterator<Item = Element>) -> Element {
    headed(title, UNDER * 0.5, rows)
}

fn headed(title: impl Into<SharedString>, under: f32, rest: impl IntoIterator<Item = Element>) -> Element {
    let rest = div().w_full().flex().flex_col().mt(px(under)).children(rest);
    div().w_full().flex().flex_col().flex_shrink_0().child(StringView::new(title).bold(true).wrap(true)).child(rest)
}

/// A page's buttons: a change of mind at the left and what comes next at the
/// right. Where the words need more room than `room` they take two rows, so
/// none is cut.
pub(crate) fn buttons(left: Vec<Button>, right: Vec<Button>, room: f32) -> Element {
    let row = || div().w_full().flex().items_center().flex_shrink_0().gap(px(m::SPACING));
    let space = || div().flex_1().min_w_0();
    let wide: f32 = left.iter().chain(&right).map(|button| button.natural_width() + m::SPACING).sum();
    if left.is_empty() || right.is_empty() || wide - m::SPACING <= room {
        return row().children(left).child(space()).children(right);
    }
    div().w_full().flex().flex_col().flex_shrink_0().gap(px(m::TIGHT)).child(row().children(left)).child(row().child(space()).children(right))
}

/// Words on one line, for a paragraph that shows only its first lines. That
/// paragraph would draw a line break as a space anyway.
pub(crate) fn flat(words: &str) -> String {
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What the person asked for, as the page repeats it.
pub(crate) struct Asked<'a> {
    pub(crate) title: SharedString,
    pub(crate) words: &'a str,
}

pub(crate) struct Working {
    job: Job,
    session: Option<Session>,
    /// What the window knows itself, before there is a session or in its
    /// place.
    own: Option<Arc<State>>,
    /// The steps belong to an open request. They stay on the page while OTalk
    /// reads the draft that closed it.
    steps: Vec<Step>,
    arrived: Option<SystemTime>,
    /// Show Terminal or Hide Terminal in this window. Without it, the
    /// person's last choice counts.
    choice: Option<bool>,
    showing: bool,
    /// The keyboard belongs in the terminal as soon as this window is in
    /// front.
    owed: bool,
    answering: bool,
    room: Size<Pixels>,
    scroll: ScrollHandle,
}

impl Working {
    pub(crate) fn new(job: Job) -> Self {
        Self { job, session: None, own: None, steps: Vec::new(), arrived: None, choice: None, showing: false, owed: false, answering: false, room: Size::default(), scroll: ScrollHandle::new() }
    }

    /// Let go of the request. Claude Code goes on with it.
    pub(crate) fn clear(&mut self) {
        *self = Self { room: self.room, choice: self.choice, ..Self::new(self.job) };
    }

    pub(crate) fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    /// What scrolls the steps, for the keys that move through a page.
    pub(crate) fn scroll(&self) -> &ScrollHandle {
        &self.scroll
    }

    /// Whether the page can say how the request stands. A session has to
    /// look for the terminal of a saved request first.
    pub(crate) fn ready<V: View>(&self, cx: &Cx<V>) -> bool {
        self.own.is_some() || self.session.as_ref().is_some_and(|session| session.ready(cx))
    }

    pub(crate) fn state<V: View>(&self, cx: &Cx<V>) -> Arc<State> {
        match (&self.own, &self.session) {
            (Some(own), _) => own.clone(),
            (None, Some(session)) => session.state(cx),
            (None, None) => Arc::new(plain(Progress::Saved, None)),
        }
    }

    /// Say how the request stands without a session.
    pub(crate) fn say(&mut self, progress: Progress, reason: Option<String>) {
        let mut state = plain(progress, reason);
        if progress == Progress::Starting {
            state.steps.push(Step { doing: Doing::Starting, at: SystemTime::now(), turning: true });
        }
        self.steps.clone_from(&state.steps);
        self.arrived = None;
        self.own = Some(Arc::new(state));
    }

    /// Follow a saved request. With a press, ask Claude Code for it. Without
    /// one nobody was asked yet, so a request that can't be followed is only
    /// saved.
    pub(crate) fn follow<V: View>(&mut self, request: Result<Box<Request>, String>, press: Option<Pressed>, hear: impl Fn(&mut V, Notice, &mut Cx<V>) + 'static, cx: &mut Cx<V>) {
        match request {
            Ok(request) => self.attach(Session::new(*request, hear, cx), press, cx),
            Err(_) if press.is_none() => self.say(Progress::Saved, None),
            Err(reason) => self.say(Progress::Stopped(Reason::Failed), Some(reason)),
        }
    }

    pub(crate) fn attach<V: View>(&mut self, session: Session, press: Option<Pressed>, cx: &mut Cx<V>) {
        self.clear();
        if self.room != Size::default() {
            session.room(self.room, cx);
        }
        if let Some(press) = press {
            session.ask(press, cx);
        }
        self.session = Some(session);
        self.changed(cx);
    }

    /// Ask for the same request again, or for the first time.
    pub(crate) fn ask<V: View>(&mut self, press: Pressed, cx: &mut Cx<V>) {
        if let Some(session) = &self.session {
            self.own = None;
            session.ask(press, cx);
            self.changed(cx);
        }
    }

    pub(crate) fn sign_in<V: View>(&mut self, press: Pressed, cx: &mut Cx<V>) {
        if let Some(session) = &self.session {
            self.own = None;
            session.sign_in(press, cx);
            self.changed(cx);
        }
    }

    /// End Claude Code and close its tab. Retire the request first, so that
    /// a late draft is refused.
    pub(crate) fn stop<V: View>(&mut self, press: Pressed, cx: &mut Cx<V>) {
        if let Some(session) = &self.session {
            session.stop(press, cx);
        }
        self.clear();
    }

    /// The draft is here, and the window reads it.
    pub(crate) fn arrived(&mut self) {
        self.arrived = Some(SystemTime::now());
    }

    /// The request stands differently. Show the terminal where the person has
    /// something to do in it, and give it the keyboard for an answer.
    pub(crate) fn changed<V: View>(&mut self, cx: &mut Cx<V>) -> Progress {
        let state = self.state(cx);
        if state.progress != Progress::Drafted {
            self.steps.clone_from(&state.steps);
            self.arrived = None;
        }
        let showing = self.shown(&state, cx);
        let showed = std::mem::replace(&mut self.showing, showing);
        let answering = asks(state.progress) && opens(&state);
        let answered = std::mem::replace(&mut self.answering, answering);
        if let Some(session) = &self.session {
            if opens(&state) && !showed {
                session.revealed(cx);
            }
            if answering && !answered {
                self.owed = !cx.is_window_active();
                if !self.owed {
                    session.focus(cx);
                }
            }
        }
        self.owed &= answering;
        cx.invalidate();
        state.progress
    }

    /// The window came to the front.
    pub(crate) fn activated<V: View>(&mut self, cx: &mut Cx<V>) {
        if std::mem::take(&mut self.owed)
            && let Some(session) = &self.session
        {
            session.focus(cx);
        }
    }

    fn shown<V: View>(&self, state: &State, cx: &Cx<V>) -> bool {
        let chosen = || self.choice.unwrap_or_else(|| self.session.as_ref().is_some_and(|session| session.terminal_shown(cx)));
        opens(state) || state.tab && !state.elsewhere && !matches!(state.progress, Progress::Stopped(Reason::Lost) | Progress::Drafted) && chosen()
    }

    pub(crate) fn terminal_shown<V: View>(&self, cx: &Cx<V>) -> bool {
        self.shown(&self.state(cx), cx)
    }

    /// Whether Show Terminal has something to show or to hide.
    pub(crate) fn can_show_terminal<V: View>(&self, cx: &Cx<V>) -> bool {
        let state = self.state(cx);
        self.session.is_some() && !opens(&state) && (state.tab || state.elsewhere || state.progress == Progress::Stopped(Reason::Lost))
    }

    /// Show Terminal and Hide Terminal. Bringing the tab back from another
    /// window needs the person's press. An agent can look at the terminal
    /// here, and that leaves the person's own choice alone.
    pub(crate) fn toggle_terminal<V: View>(&mut self, cx: &mut Cx<V>) -> bool {
        let state = self.state(cx);
        let Some(session) = self.session.as_ref().filter(|_| self.can_show_terminal(cx)) else { return false };
        let back = state.elsewhere || state.progress == Progress::Stopped(Reason::Lost);
        let show = back || !self.shown(&state, cx);
        if back {
            let Some(press) = agent::pressed(cx) else { return false };
            session.take_back(press, cx);
        }
        if !olo_kit::agent::invoking() {
            session.keep_terminal_shown(show, cx);
        }
        self.choice = Some(show);
        self.showing = show && !back;
        cx.invalidate();
        true
    }

    fn laid_out<V: View>(&mut self, room: Size<Pixels>, cx: &mut Cx<V>) {
        if self.room != room {
            self.room = room;
            if let Some(session) = &self.session {
                session.room(room, cx);
            }
        }
    }

    /// What the page says at its top. OTalk checks a draft before the page
    /// that shows it takes over.
    pub(crate) fn header<V: View>(&self, icon: &SharedString, app: &str, cx: &Cx<V>) -> Element {
        let state = self.state(cx);
        let (title, said) = match state.progress {
            Progress::Drafted => (tr!("Your draft has arrived").to_owned(), tr!("OTalk is checking it before you try it.").to_owned()),
            _ => state.words(self.job, app),
        };
        header(matches!(state.progress, Progress::Stopped(_)), icon, title, said)
    }

    /// The main part of the page. The terminal hears its size while it is
    /// hidden too, so Claude Code draws a question whole before it shows.
    /// `of` finds this page in its window.
    pub(crate) fn body<V: View>(&self, asked: Asked<'_>, of: fn(&mut V) -> &mut Working, cx: &mut Cx<V>) -> Element {
        let state = self.state(cx);
        let shown = self.session.as_ref().filter(|_| self.shown(&state, cx));
        let main = shown.map_or_else(|| self.progress(asked, cx), Session::terminal);
        div().flex_1().min_h_0().min_w_0().child(main).on_bounds_changed(cx.listener(move |v: &mut V, b: &Bounds<Pixels>, cx| of(v).laid_out(b.size, cx)))
    }

    fn progress<V: View>(&self, asked: Asked<'_>, cx: &mut Cx<V>) -> Element {
        // The newest step stays in view, unless the person scrolled back to
        // read. These ends are from before the page is laid out again.
        if self.scroll.max_offset().height + self.scroll.offset().y <= px(1.0) {
            self.scroll.scroll_to_bottom(cx);
        }
        // A long request leaves room for what comes after it. Its tip has the
        // rest of the words.
        let mut sections = vec![titled(asked.title, StringView::new(flat(asked.words)).lines(4))];
        // A row that still turned was the sending of the draft that is here.
        let steps: Vec<_> = self.steps.iter().filter(|step| !step.turning || self.arrived.is_none()).collect();
        // Claude Code checks and corrects a draft many times. Each kind of
        // work has one row, for the last time.
        let last = steps.iter().enumerate().filter(|(i, step)| steps[i + 1..].iter().all(|later| later.doing != step.doing));
        let mut rows: Vec<_> = last.map(|(_, step)| step_row(if step.turning { StepState::Working } else { StepState::Done }, step.words().to_owned(), clock(step.at))).collect();
        rows.extend(self.arrived.map(|at| step_row(StepState::Working, en!("Checking the draft"), clock(at))));
        if !rows.is_empty() {
            sections.push(listed(en!("Progress"), rows));
        }
        well(&self.scroll, sections)
    }

    pub(crate) fn acts<V: View>(&self, cx: &Cx<V>) -> Acts {
        let state = self.state(cx);
        acts(self.job, &state, self.shown(&state, cx))
    }

    /// A button for `act`. The window adds what a click does.
    pub(crate) fn button<V: View>(&self, act: Act, default: bool, free: bool, cx: &Cx<V>) -> Button {
        let ready = match act {
            Act::ShowTerminal | Act::HideTerminal => self.can_show_terminal(cx),
            _ => free,
        };
        let button = Button::new(act.label()).id(act.command()).default(default).enabled(ready);
        if act == Act::HideTerminal { button.tip("Press Ctrl+Shift+F6 to move the keyboard out of the terminal.") } else { button }
    }
}
