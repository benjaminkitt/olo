//! Claude Code at work on what a person asked for: a change to an app, help
//! with an update, or a draft of New App. A window holds a [`Session`], and
//! [`Follow`] tells an app the same while no window shows the request. Only
//! a person’s press starts, stops or answers Claude Code. Nothing here
//! accepts a draft.

mod course;
mod engine;
mod local;
mod memory;
mod progress;
mod screen;
mod stream;
mod terminal;
mod workspace;

use std::{
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use olo_kit::{Child, Cx, Element, Pixels, Size, View, tr};
use olo_rex_manage::Otalk;
use tokio::sync::watch;

use self::{
    engine::{Engine, News},
    memory::{Files, Kept},
    stream::Look,
    terminal::Pane,
};
pub use self::{
    progress::{Doing, Job, Limit, Progress, Reason, State, Step},
    workspace::{Draft, Side, Workspace},
};

/// Checks the request once more and prepares the folder Claude Code runs in,
/// right before its tab opens. Keep the locks until Rex has the tab.
pub type Launch = Arc<dyn Fn() -> Result<(PathBuf, Vec<std::fs::File>)> + Send + Sync>;

/// What Claude Code needs for a saved request. To make one starts nothing.
#[derive(Clone)]
pub struct Request {
    pub launch: Launch,
    /// What its tab is called, the words it starts with and its folder.
    pub handoff: Otalk,
    pub profile: PathBuf,
    /// Its tab and its conversation are remembered by this.
    pub id: String,
    /// The question that its draft answers. New App has none.
    pub question: Option<Question>,
    /// What Ask Again says in the conversation that is there.
    pub again: String,
    /// The commands that Claude Code can run without a question.
    pub allow: Vec<String>,
}

impl Request {
    /// Whether Claude Code was asked for it before. It reads the disk.
    pub fn asked(&self) -> bool {
        Files::new(&self.profile, &self.id).kept() != Kept::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub app: String,
    pub id: String,
    /// The revision of the app that the draft is for.
    pub base: String,
}

/// The name of a question’s request.
pub fn request_id(app: &str, question: &str) -> String {
    format!("change/{app}/{question}")
}

/// Whether Claude Code is on this computer. It reads the disk.
pub fn installed() -> bool {
    local::program().is_some()
}

/// The button that shows the tab in Rex. The Rex client has the tab in a
/// window of its own.
pub fn rex_label() -> &'static str {
    if olo_rex::HostedRex::runs_here() { tr!("Go to Tab") } else { tr!("Open in Rex") }
}

/// A person pressed a button in the window in front. Take it where the press
/// arrives and carry it through a worker. Another window can be in front when
/// that is done.
pub struct Pressed(());

/// None for a command from a program, and for a window behind another.
pub fn pressed<V: View>(cx: &Cx<V>) -> Option<Pressed> {
    (!olo_kit::agent::invoking() && cx.is_window_active()).then_some(Pressed(()))
}

/// What a window hears from its session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The request stands differently.
    Changed,
    /// Ctrl+Shift+F6 in the terminal. Move the keyboard on.
    LeftTerminal,
    /// A command didn’t work. One line for the person.
    Failed(String),
}

/// One request in a window: how it stands, its terminal and the commands for
/// it. Dropping it lets go of the tab, and Claude Code goes on. A press on
/// Ask, Sign In or Stop is carried out even then.
pub struct Session {
    pane: Child<Pane>,
    prompt: String,
    alive: Rc<()>,
}

impl Session {
    /// Find what is remembered for the request and connect to a tab that
    /// still runs. This starts nothing, and it leaves the tab to another
    /// window that shows it.
    pub fn new<V: View>(request: Request, hear: impl Fn(&mut V, Notice, &mut Cx<V>) + 'static, cx: &mut Cx<V>) -> Self {
        let prompt = request.handoff.prompt.clone();
        let session = Self { pane: cx.new_view(|cx| Pane::new(Some(request), cx)), prompt, alive: Rc::new(()) };
        let alive = Rc::downgrade(&session.alive);
        cx.subscribe(&session.pane, move |v, notice: &Notice, cx| {
            // A notice can be on its way when the window lets go.
            if alive.strong_count() > 0 {
                hear(v, notice.clone(), cx);
            }
        });
        session
    }

    pub fn state<V: View>(&self, cx: &Cx<V>) -> Arc<State> {
        self.pane.read(cx).state.clone()
    }

    /// Whether the state counts yet. A session first looks for the tab of a
    /// saved request. It says `Changed` when it is done.
    pub fn ready<V: View>(&self, cx: &Cx<V>) -> bool {
        self.pane.read(cx).ready
    }

    /// The whole text that Claude Code gets, for Copy Prompt.
    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    /// The terminal alone. It fills the box that it stands in.
    pub fn terminal(&self) -> Element {
        self.pane.element()
    }

    /// The size of that box. Say it while the terminal is hidden too, so
    /// that Claude Code draws for the size the person will see.
    pub fn room<V: View>(&self, room: Size<Pixels>, cx: &mut Cx<V>) {
        self.pane.update(cx, |pane, _| pane.room(room));
    }

    pub fn focus<V: View>(&self, cx: &mut Cx<V>) {
        self.pane.update(cx, |pane, cx| pane.focus(cx));
    }

    pub fn has_focus<V: View>(&self, cx: &Cx<V>) -> bool {
        self.pane.is_focused(cx)
    }

    /// The terminal came up by itself. It takes no key for half a second.
    pub fn revealed<V: View>(&self, cx: &mut Cx<V>) {
        self.pane.update(cx, |pane, _| pane.revealed());
    }

    /// The person’s last choice of Show Terminal or Hide Terminal, for every
    /// request of the profile. False until it is read.
    pub fn terminal_shown<V: View>(&self, cx: &Cx<V>) -> bool {
        self.pane.read(cx).shown()
    }

    pub fn keep_terminal_shown<V: View>(&self, shown: bool, cx: &mut Cx<V>) {
        self.pane.update(cx, |pane, _| pane.keep_shown(shown));
    }

    /// “copy”, “paste” and “select-all” for a terminal that has the
    /// keyboard. False if it doesn’t take the command.
    pub fn edit<V: View>(&self, command: &str, cx: &mut Cx<V>) -> bool {
        self.pane.update(cx, |pane, cx| pane.command(command, cx))
    }

    /// Ask Claude Code, and Ask Again. It goes on in the conversation of the
    /// request if there is one.
    pub fn ask<V: View>(&self, _: Pressed, cx: &mut Cx<V>) {
        self.pane.update(cx, |pane, cx| pane.ask(cx));
    }

    /// Sign in to Claude Code in the same terminal. The request starts once
    /// that worked.
    pub fn sign_in<V: View>(&self, _: Pressed, cx: &mut Cx<V>) {
        self.pane.update(cx, |pane, cx| pane.sign_in(cx));
    }

    /// End Claude Code and close the tab that OTalk opened. The question
    /// stays as it is. Retire it first, so that a late draft is refused.
    pub fn stop<V: View>(&self, _: Pressed, cx: &mut Cx<V>) {
        self.pane.update(cx, |pane, cx| pane.stop(cx));
    }

    /// Show the tab in Rex. This session goes on watching it.
    pub fn open_in_rex<V: View>(&self, _: Pressed, cx: &mut Cx<V>) {
        self.pane.read(cx).show_tab();
    }

    /// Show the tab here, also when another window has it or the connection
    /// was lost.
    pub fn take_back<V: View>(&self, _: Pressed, cx: &mut Cx<V>) {
        self.pane.read(cx).take_back();
    }

    /// A session for a test of a window. It only says what it is told.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn shows<V: View>(state: State, cx: &mut Cx<V>) -> Self {
        let session = Self { pane: cx.new_view(|cx| Pane::new(None, cx)), prompt: String::new(), alive: Rc::new(()) };
        session.tell(state, cx);
        session
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn tell<V: View>(&self, state: State, cx: &mut Cx<V>) {
        self.pane.update(cx, |pane, cx| pane.tell(state, cx));
    }
}

/// How a request stands while no window shows it. It watches the files and
/// the tab as a window does, and it starts, answers and closes nothing.
pub struct Follow {
    state: Arc<Mutex<Arc<State>>>,
    _engine: Engine,
}

impl Follow {
    /// `changed` hears the first state and each other one after it, on a
    /// thread of the follower’s own.
    pub fn new(request: Request, changed: impl Fn(Arc<State>) + Send + Sync + 'static) -> Self {
        let state = Arc::new(Mutex::new(Arc::new(State::saved())));
        let latest = state.clone();
        let tell = Arc::new(move |news| {
            if let News::State { ready: true, state, .. } = news {
                *latest.lock().unwrap_or_else(|e| e.into_inner()) = state.clone();
                changed(state);
            }
        });
        let (_, look) = watch::channel(Look::default());
        Self { state, _engine: Engine::start(request, false, look, tell) }
    }

    pub fn state(&self) -> Arc<State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[cfg(test)]
#[allow(dead_code)] // (Shared: each test uses some of it.)
#[path = "../../rex-manage/src/open/stand_in.rs"]
mod stand_in;

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{
        ParentElement as _, Styled as _, WindowHandle, div,
        lint::{self, Lint},
        widgets::StringView,
    };

    /// The home of a program of this test’s own, with no Claude Code and no
    /// Rex server. None in the program that started it.
    fn alone() -> Option<PathBuf> {
        let scratch = tempfile::Builder::new().prefix("otalk-agent-").tempdir_in("/var/tmp").unwrap();
        let ran = lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.path();
            child.env_clear().env("OLO_LANGUAGE", "en").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
            child.envs(std::env::var_os("LD_LIBRARY_PATH").map(|path| ("LD_LIBRARY_PATH", path)));
            child.env("HOME", home).env("TMPDIR", home).env("PATH", home.join("bin")).env("XDG_RUNTIME_DIR", home.join("run")).env("REX_SERVER_SOCKET", home.join("absent.sock"));
        });
        ran.is_none().then(|| PathBuf::from(std::env::var_os("HOME").unwrap()))
    }

    fn request(home: PathBuf) -> Request {
        let handoff = Otalk { title: "Hours change".into(), prompt: "Add a week total.".into(), folder: home.clone() };
        Request { launch: Arc::new(|| unreachable!()), handoff, profile: home, id: "new/hours".into(), question: None, again: String::new(), allow: Vec::new() }
    }

    /// A window that shows a request, with what it heard.
    struct Desk {
        session: Session,
        heard: Vec<Notice>,
    }

    impl View for Desk {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let (title, sentence) = self.session.state(cx).words(Job::Change, "Hours");
            div().size_full().flex().flex_col().child(StringView::new(title)).child(StringView::new(sentence)).child(div().flex_1().min_h_0().child(self.session.terminal()))
        }
    }

    fn open(request: Request) -> WindowHandle<Desk> {
        let hear = |desk: &mut Desk, notice, cx: &mut Cx<Desk>| {
            desk.heard.push(notice);
            cx.invalidate();
        };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Hours", 840., 560.), move |cx| Desk { session: Session::new(request, hear, cx), heard: Vec::new() });
        lint::until_drawn(&window, "what the request’s files say", |desk, cx| desk.session.ready(cx));
        window
    }

    #[test]
    fn a_window_says_that_claude_code_is_not_installed() {
        let Some(home) = alone() else { return };
        let _lint = Lint::new();
        let window = open(request(home));
        let progress = lint::drawn(&window, |cx| {
            cx.update_main_view(|desk: &mut Desk, cx| {
                assert_eq!(desk.session.state(cx).progress, Progress::Saved);
                desk.session.ask(Pressed(()), cx);
                desk.session.state(cx).progress
            })
            .unwrap()
        });
        // The press shows at once. What comes of it takes a moment.
        assert_eq!(progress, Progress::Starting);
        lint::until_drawn(&window, "why it didn’t start", |desk, cx| desk.session.state(cx).progress == Progress::Stopped(Reason::NotInstalled));
        assert!(lint::nodes(&window).iter().any(|node| node.name.as_deref() == Some("Claude Code isn’t installed")));
        window.close();
    }

    /// A window for a request whose tab is kept, and how its button for Rex
    /// is called. This runs on a desktop with the OTalk client alone.
    fn with_a_tab(rex: bool) -> Option<(Lint, WindowHandle<Desk>, &'static str)> {
        let home = alone()?;
        stand_in::otalk_client();
        if rex {
            olo_rex::HostedRex::prepare(&home.join("terminal")).unwrap();
        }
        let request = request(home);
        let tab = memory::Tab { session_id: "s".into(), window_id: "w".into(), block_id: "b".into() };
        Files::new(&request.profile, &request.id).keep(&Kept::new(tab, None, false)).unwrap();
        let lint = Lint::new();
        let window = open(request);
        lint::drawn(&window, |cx| cx.update_main_view(|desk: &mut Desk, cx| desk.session.open_in_rex(Pressed(()), cx)).unwrap());
        Some((lint, window, rex_label()))
    }

    #[test]
    fn another_apps_tab_opens_in_the_rex_client_this_desktop_has() {
        let Some((_lint, window, label)) = with_a_tab(false) else { return };
        assert_eq!(label, "Open in Rex");
        assert_eq!(stand_in::starts(), "otalk|open|rex|rex://show?host=id%3Alocal&session=s&block=b");
        window.close();
    }

    #[test]
    fn the_rex_client_goes_to_a_tab_itself() {
        let Some((_lint, window, label)) = with_a_tab(true) else { return };
        assert_eq!(label, "Go to Tab");
        // It asked itself for a workspace. Nothing runs the client here to
        // open one, and no second client was started for it.
        let failed = Notice::Failed("The workspace closed before it appeared.".into());
        lint::until_drawn(&window, "why the tab didn’t show", move |desk, _| desk.heard.contains(&failed));
        assert_eq!(stand_in::started(), "");
        window.close();
    }
}
